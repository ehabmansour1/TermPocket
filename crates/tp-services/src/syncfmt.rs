//! The encrypted formats of Upload/Get (M4 §3.3–3.7): objects (one chunk of a blob or bundle),
//! records (an envelope around a JSON body), the body types, record packing, the receiver's
//! checks, stream materialisation and the rollback check.
//!
//! Every object and record has its own random 16-byte salt, hence its own AES-256-GCM key and
//! nonce from HKDF(K, salt). The AAD binds the header and the object id (objects) or
//! `dev, dseq, tags, objs` (records), so the relay can neither swap chunks nor move records.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::Sha256;

use crate::error::SvcError;
use crate::synckey::{stream_id, SyncKey};
use crate::util::{hex, is_id_byte, is_lower_hex, random_bytes};

const OBJ_MAGIC: &[u8; 4] = b"TPO1";
const REC_MAGIC: &[u8; 4] = b"TPR1";
const OBJ_HEADER: usize = 48;
const REC_HEADER: usize = 32;
const GCM_TAG: usize = 16;
const OBJ_INFO: &[u8] = b"termpocket-sync v1 obj";
const REC_INFO: &[u8] = b"termpocket-sync v1 rec";
const VAULT_MAGIC: &[u8; 4] = b"TPV1";
const VAULT_HEADER: usize = 32;
const VAULT_INFO: &[u8] = b"termpocket-sync v1 vault";
const VAULT_AAD: &str = "tp-vault-v1\n";
/// A sealed vault ref body (relay 1.3 limit, decoded).
pub(crate) const VAULT_BODY_MAX: usize = 65_536;
/// Unsaved buffers per `buffers` record.
const BUFFERS_MAX: usize = 64;
/// Characters of a record `body` (relay limit).
const BODY_MAX: usize = 65_536;
/// JSON of one packed record before sealing.
const JSON_MAX: usize = 120 * 1024;
/// A record's JSON never inflates to more than this.
const JSON_INFLATE_CAP: u64 = 4 * 1024 * 1024;
/// Object ids per record (relay limit).
const OBJS_MAX: usize = 256;
/// The chunk size of the live path (and the largest a relay allows): 1 MiB − 1024.
pub(crate) const LIVE_CHUNK: u64 = 1_047_552;
/// The smallest chunk a receiver accepts (64 KiB − 1024).
const CHUNK_MIN: u64 = 64_512;
/// The largest file (and uploaded base) a receiver accepts.
const FILE_MAX: u64 = 8 * 1024 * 1024;
/// The largest bundle a receiver accepts.
const BUNDLE_MAX: u64 = 32 * 1024 * 1024;
/// Files kept per stream.
const STREAM_FILES_MAX: usize = 5000;
/// Paths of a record's `got` (2.4, C5.1c).
pub(crate) const GOT_MAX: usize = 2000;
/// An incomplete `set` is dropped after this long.
const SET_TTL_MS: u64 = 10 * 60 * 1000;
/// The processed set keeps dseqs this long and this many per device.
const SEEN_TTL_MS: u64 = 31 * 24 * 3600 * 1000;
const SEEN_MAX: usize = 20_000;
const DAMAGED: &str = "an uploaded file was damaged or changed on your server; it was not used";
const NEWER: &str =
    "this upload was made by a newer TermPocket: update TermPocket on this computer";

// ---- keys, AEAD, deflate --------------------------------------------------------------------

/// AES key and nonce from `HKDF-SHA256(salt, K, info, 44)`.
fn derive(k: &[u8; 16], salt: &[u8], info: &[u8]) -> Result<([u8; 32], [u8; 12]), String> {
    let hk = Hkdf::<Sha256>::new(Some(salt), k);
    let mut okm = [0u8; 44];
    if hk.expand(info, &mut okm).is_err() {
        return Err("could not derive a sync key".to_string());
    }
    let (a, b) = okm.split_at(32);
    let mut key = [0u8; 32];
    let mut nonce = [0u8; 12];
    copy_into(&mut key, a);
    copy_into(&mut nonce, b);
    Ok((key, nonce))
}

fn copy_into(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d = *s;
    }
}

fn encrypt(key: &[u8; 32], nonce: &[u8; 12], msg: &[u8], aad: &[u8]) -> Result<Vec<u8>, String> {
    let Ok(cipher) = Aes256Gcm::new_from_slice(key) else {
        return Err("could not set up the cipher".to_string());
    };
    let nonce = Nonce::from(*nonce);
    match cipher.encrypt(&nonce, Payload { msg, aad }) {
        Ok(ct) => Ok(ct),
        Err(_) => Err("encryption failed".to_string()),
    }
}

fn decrypt(key: &[u8; 32], nonce: &[u8; 12], ct: &[u8], aad: &[u8]) -> Option<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(key).ok()?;
    let payload = Payload { msg: ct, aad };
    let nonce = Nonce::from(*nonce);
    cipher.decrypt(&nonce, payload).ok()
}

/// Raw deflate (RFC 1951), level 6.
fn deflate(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut enc = DeflateEncoder::new(Vec::new(), Compression::new(6));
    if let Err(e) = enc.write_all(raw) {
        return Err(format!("compression failed: {e}"));
    }
    enc.finish().map_err(|e| format!("compression failed: {e}"))
}

/// Inflates at most `cap` bytes; `None` when the data is broken or inflates to more.
fn inflate(data: &[u8], cap: u64) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut reader = DeflateDecoder::new(data).take(cap.saturating_add(1));
    reader.read_to_end(&mut out).ok()?;
    if out.len() as u64 > cap {
        return None;
    }
    Some(out)
}

/// The smaller of deflated and stored: (codec, bytes).
fn compress(raw: &[u8]) -> Result<(u8, Vec<u8>), String> {
    let deflated = deflate(raw)?;
    if deflated.len() < raw.len() {
        return Ok((1, deflated));
    }
    Ok((0, raw.to_vec()))
}

fn damaged() -> SvcError {
    SvcError::new("E_SYNC_DAMAGED", DAMAGED)
}

fn newer() -> SvcError {
    SvcError::new("E_SYNC_DAMAGED", NEWER)
}

/// E_SYNC_KEY for a header whose kid is not ours.
fn other_key(kid: &[u8]) -> SvcError {
    let kid = hex(kid);
    let message = format!("this upload was made with a different sync key (key {kid})");
    SvcError::new("E_SYNC_KEY", message).with_data(json!({"kid": kid}))
}

fn be_u32(bytes: &[u8], at: usize) -> Option<u32> {
    let slice = bytes.get(at..at + 4)?;
    Some(u32::from_be_bytes(slice.try_into().ok()?))
}

fn be_u64(bytes: &[u8], at: usize) -> Option<u64> {
    let slice = bytes.get(at..at + 8)?;
    Some(u64::from_be_bytes(slice.try_into().ok()?))
}

fn salt_of(bytes: &[u8]) -> Option<[u8; 16]> {
    bytes.get(16..32)?.try_into().ok()
}

// ---- objects --------------------------------------------------------------------------------

/// How a blob (or bundle) is cut into relay objects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlobPlan {
    /// The git oid, or `bundle:<sha256 hex>`.
    pub o: String,
    pub size: u64,
    pub chunk: u64,
    pub ids: Vec<String>,
}

/// `n = max(1, ceil(size / chunk))`.
fn chunk_count(size: u64, chunk: u64) -> u64 {
    size.div_ceil(chunk.max(1)).max(1)
}

/// The plan of a blob: one id per chunk.
pub(crate) fn plan_blob(key: &SyncKey, o: &str, size: u64, chunk: u64) -> BlobPlan {
    let chunk = chunk.max(1);
    let n = u32::try_from(chunk_count(size, chunk)).unwrap_or(u32::MAX);
    let ids = (0..n).map(|i| key.obj_id(o, chunk, i)).collect();
    BlobPlan {
        o: o.to_string(),
        size,
        chunk,
        ids,
    }
}

/// The raw length of chunk `i` (0 for the one chunk of an empty blob).
fn chunk_len(plan: &BlobPlan, i: u32) -> u64 {
    let start = u64::from(i).saturating_mul(plan.chunk);
    let end = start.saturating_add(plan.chunk).min(plan.size);
    end.saturating_sub(start)
}

/// Encrypts chunk `i` (its raw bytes) with a fresh random salt.
pub(crate) fn seal_chunk(
    key: &SyncKey,
    plan: &BlobPlan,
    i: u32,
    raw: &[u8],
) -> Result<Vec<u8>, String> {
    let salt = random_bytes::<16>()?;
    seal_chunk_salted(key, plan, i, raw, salt)
}

/// [`seal_chunk`] with a given salt (tests use the §3.9 vectors).
fn seal_chunk_salted(
    key: &SyncKey,
    plan: &BlobPlan,
    i: u32,
    raw: &[u8],
    salt: [u8; 16],
) -> Result<Vec<u8>, String> {
    let Some(id) = plan.ids.get(i as usize) else {
        return Err("chunk index out of range".to_string());
    };
    if raw.len() as u64 != chunk_len(plan, i) {
        return Err("chunk has the wrong length".to_string());
    }
    let n = u32::try_from(plan.ids.len()).unwrap_or(u32::MAX);
    let (codec, plain) = compress(raw)?;
    let mut out = Vec::with_capacity(OBJ_HEADER + plain.len() + GCM_TAG);
    out.extend_from_slice(OBJ_MAGIC);
    out.extend_from_slice(&[codec, 0, 0, 0]);
    out.extend_from_slice(&key.kid());
    out.extend_from_slice(&salt);
    out.extend_from_slice(&i.to_be_bytes());
    out.extend_from_slice(&n.to_be_bytes());
    out.extend_from_slice(&plan.size.to_be_bytes());
    let mut aad = out.clone();
    aad.extend_from_slice(id.as_bytes());
    let (k, nonce) = derive(key.k(), &salt, OBJ_INFO)?;
    let ct = encrypt(&k, &nonce, &plain, &aad)?;
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Checks and decrypts chunk `i` of `plan` (§3.3 receiver checks, in order). Returns the raw
/// chunk bytes; the blob's oid is verified by the caller (git) once all chunks are joined.
pub(crate) fn open_chunk(
    key: &SyncKey,
    plan: &BlobPlan,
    i: u32,
    obj: &[u8],
) -> Result<Vec<u8>, SvcError> {
    if obj.len() < OBJ_HEADER + GCM_TAG {
        return Err(damaged());
    }
    let header = obj.get(..OBJ_HEADER).ok_or_else(damaged)?;
    if header.get(..4) != Some(OBJ_MAGIC.as_slice()) {
        return Err(damaged());
    }
    let codec = header.get(4).copied().unwrap_or(255);
    if codec == 2 {
        return Err(newer());
    }
    if codec > 1 || header.get(5..8) != Some([0u8, 0, 0].as_slice()) {
        return Err(damaged());
    }
    let kid = header.get(8..16).unwrap_or_default();
    if kid != key.kid().as_slice() {
        return Err(other_key(kid));
    }
    let salt = salt_of(header).ok_or_else(damaged)?;
    let got_i = be_u32(header, 32).ok_or_else(damaged)?;
    let got_n = be_u32(header, 36).ok_or_else(damaged)?;
    let got_size = be_u64(header, 40).ok_or_else(damaged)?;
    if got_n == 0 || got_i >= got_n {
        return Err(damaged());
    }
    let want_n = plan.ids.len() as u64;
    if got_i != i || u64::from(got_n) != want_n || got_size != plan.size {
        return Err(damaged());
    }
    let id = plan.ids.get(i as usize).ok_or_else(damaged)?;
    let mut aad = header.to_vec();
    aad.extend_from_slice(id.as_bytes());
    let (k, nonce) = derive(key.k(), &salt, OBJ_INFO).map_err(|_| damaged())?;
    let ct = obj.get(OBJ_HEADER..).unwrap_or_default();
    let plain = decrypt(&k, &nonce, ct, &aad).ok_or_else(damaged)?;
    let want = chunk_len(plan, i);
    let raw = match codec {
        1 => inflate(&plain, want).ok_or_else(damaged)?,
        _ => plain,
    };
    if raw.len() as u64 != want {
        return Err(damaged());
    }
    Ok(raw)
}

// ---- record bodies --------------------------------------------------------------------------

/// `body.stream`: who uploaded, from which checkout and branch.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct StreamInfo {
    pub machine: String,
    pub name: String,
    pub wt: String,
    pub branch: String,
    pub head: Option<String>,
    pub upstream: Option<String>,
    #[serde(rename = "upstreamOid")]
    pub upstream_oid: Option<String>,
    pub pushed: bool,
}

/// `body.repo`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct RepoInfo {
    /// "sha1" or "sha256".
    pub hash: String,
}

/// `body.set` (Upload all, possibly in parts; replaces only paths under `scope`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SetInfo {
    pub id: String,
    pub part: u32,
    pub parts: u32,
    #[serde(default)]
    pub scope: String,
}

/// The base (the uploader's HEAD version) of a file entry; `objs: None` = not uploaded.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct BaseRef {
    pub oid: String,
    pub size: u64,
    pub objs: Option<Vec<String>>,
}

/// One file of a `put` or `set` record (§3.5). `mode`, `oid`, `size`, `chunk`, `objs` are set
/// for `put`/`rename`; `chunk` is also set on a `delete` whose base is uploaded.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct FileEntry {
    /// Top-relative, '/'-separated, as git spells it.
    pub path: String,
    /// "put", "delete" or "rename".
    pub op: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orig: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objs: Option<Vec<String>>,
    #[serde(default)]
    pub base: Option<BaseRef>,
    /// The oid this uploader last received from its peer for this path (2.4, C5.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev: Option<String>,
}

/// `body.commits` of a `bundle` record.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Commits {
    /// `bundle:<sha256 hex>`.
    pub id: String,
    pub size: u64,
    pub chunk: u64,
    pub objs: Vec<String>,
    pub base: String,
    pub tip: String,
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub count: u32,
    #[serde(default)]
    pub subjects: Vec<String>,
}

/// The JSON inside a record envelope (§3.5).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Body {
    pub v: u32,
    /// "put", "set", "retract", "bundle" or "buffers".
    pub kind: String,
    #[serde(default)]
    pub at: u64,
    #[serde(default)]
    pub stream: StreamInfo,
    #[serde(default)]
    pub repo: RepoInfo,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set: Option<SetInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commits: Option<Commits>,
    /// `buffers`: the editor origin of each unsaved buffer (path → origin).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub origins: BTreeMap<String, String>,
    /// What the uploader last received per path (path → oid; 2.4, C5.1c).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub got: BTreeMap<String, String>,
}

/// A sealed record, ready for `POST /sync/v1/log` (the relay-readable header plus `body`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sealed {
    pub dseq: u64,
    pub tags: Vec<String>,
    pub objs: Vec<String>,
    pub body: String,
}

/// A stored relay line (`GET /sync/v1/log`), or a record of an export page (`dev` =
/// `live:<nonce>`, `seq` 0).
#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
pub(crate) struct RelayLine {
    #[serde(default)]
    pub seq: u64,
    pub dev: String,
    pub dseq: u64,
    pub tags: Vec<String>,
    #[serde(default)]
    pub objs: Vec<String>,
    pub body: String,
}

/// Every object id a body refers to, in order of appearance, without duplicates: the relay
/// header's `objs`.
pub(crate) fn body_objs(body: &Body) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut add = |ids: &[String]| {
        for id in ids {
            if seen.insert(id.clone()) {
                out.push(id.clone());
            }
        }
    };
    for f in &body.files {
        if let Some(objs) = &f.objs {
            add(objs);
        }
        if let Some(objs) = f.base.as_ref().and_then(|b| b.objs.as_ref()) {
            add(objs);
        }
    }
    if let Some(c) = &body.commits {
        add(&c.objs);
    }
    out
}

// ---- records --------------------------------------------------------------------------------

/// `A = dev + "\n" + dseq + "\n" + tags.join(",") + "\n" + objs.join(",")`.
fn record_aad(header: &[u8], dev: &str, dseq: u64, tags: &[String], objs: &[String]) -> Vec<u8> {
    let mut aad = header.to_vec();
    let text = format!("{dev}\n{dseq}\n{}\n{}", tags.join(","), objs.join(","));
    aad.extend_from_slice(text.as_bytes());
    aad
}

/// Seals a record body (its objs are taken from the body) with a fresh salt.
pub(crate) fn seal_record(
    key: &SyncKey,
    dev: &str,
    dseq: u64,
    tags: &[String],
    body: &Body,
) -> Result<Sealed, String> {
    let objs = body_objs(body);
    let json = serde_json::to_vec(body).map_err(|e| format!("could not encode a record: {e}"))?;
    let salt = random_bytes::<16>()?;
    let text = seal_record_json(key, dev, dseq, tags, &objs, &json, salt)?;
    Ok(Sealed {
        dseq,
        tags: tags.to_vec(),
        objs,
        body: text,
    })
}

/// The envelope of `json` as base64url without padding.
fn seal_record_json(
    key: &SyncKey,
    dev: &str,
    dseq: u64,
    tags: &[String],
    objs: &[String],
    json: &[u8],
    salt: [u8; 16],
) -> Result<String, String> {
    let (codec, plain) = compress(json)?;
    let mut out = Vec::with_capacity(REC_HEADER + plain.len() + GCM_TAG);
    out.extend_from_slice(REC_MAGIC);
    out.extend_from_slice(&[codec, 0, 0, 0]);
    out.extend_from_slice(&key.kid());
    out.extend_from_slice(&salt);
    let aad = record_aad(&out, dev, dseq, tags, objs);
    let (k, nonce) = derive(key.k(), &salt, REC_INFO)?;
    let ct = encrypt(&k, &nonce, &plain, &aad)?;
    out.extend_from_slice(&ct);
    Ok(URL_SAFE_NO_PAD.encode(out))
}

/// Opens a record line: the AAD is rebuilt from the line as stored (`dev` from the relay), so a
/// record moved to another device or with other tags/objs fails to decrypt.
pub(crate) fn open_record(key: &SyncKey, line: &RelayLine) -> Result<Body, SvcError> {
    let json = open_record_json(key, line)?;
    serde_json::from_slice::<Body>(&json).map_err(|_| damaged())
}

fn open_record_json(key: &SyncKey, line: &RelayLine) -> Result<Vec<u8>, SvcError> {
    if line.body.len() > BODY_MAX {
        return Err(damaged());
    }
    let bytes = URL_SAFE_NO_PAD.decode(&line.body).map_err(|_| damaged())?;
    if bytes.len() < REC_HEADER + GCM_TAG {
        return Err(damaged());
    }
    let header = bytes.get(..REC_HEADER).ok_or_else(damaged)?;
    if header.get(..4) != Some(REC_MAGIC.as_slice()) {
        return Err(damaged());
    }
    let codec = header.get(4).copied().unwrap_or(255);
    if codec == 2 {
        return Err(newer());
    }
    if codec > 1 || header.get(5..8) != Some([0u8, 0, 0].as_slice()) {
        return Err(damaged());
    }
    let kid = header.get(8..16).unwrap_or_default();
    if kid != key.kid().as_slice() {
        return Err(other_key(kid));
    }
    let salt = salt_of(header).ok_or_else(damaged)?;
    let aad = record_aad(header, &line.dev, line.dseq, &line.tags, &line.objs);
    let (k, nonce) = derive(key.k(), &salt, REC_INFO).map_err(|_| damaged())?;
    let ct = bytes.get(REC_HEADER..).unwrap_or_default();
    let plain = decrypt(&k, &nonce, ct, &aad).ok_or_else(damaged)?;
    match codec {
        1 => inflate(&plain, JSON_INFLATE_CAP).ok_or_else(damaged),
        _ => Ok(plain),
    }
}

// ---- vault refs (relay 1.3) -------------------------------------------------------------------

/// `header ‖ "tp-vault-v1\n" ‖ tag`: a body copied to another tag does not open.
fn vault_aad(header: &[u8], tag: &str) -> Vec<u8> {
    let mut aad = header.to_vec();
    aad.extend_from_slice(VAULT_AAD.as_bytes());
    aad.extend_from_slice(tag.as_bytes());
    aad
}

fn sealing_failed(e: String) -> SvcError {
    SvcError::new("E_IO", format!("sync: {e}"))
}

/// Seals the body of a vault ref: `TPV1`, codec, kid and a fresh salt (32 bytes), then
/// AES-256-GCM of the (deflated when smaller) plaintext with a key from HKDF(K, salt).
pub(crate) fn seal_vault(key: &SyncKey, tag: &str, plain: &[u8]) -> Result<Vec<u8>, SvcError> {
    let salt = random_bytes::<16>().map_err(sealing_failed)?;
    seal_vault_salted(key, tag, plain, salt).map_err(sealing_failed)
}

/// [`seal_vault`] with a given salt (the test vector).
fn seal_vault_salted(
    key: &SyncKey,
    tag: &str,
    plain: &[u8],
    salt: [u8; 16],
) -> Result<Vec<u8>, String> {
    let (codec, packed) = compress(plain)?;
    let mut out = Vec::with_capacity(VAULT_HEADER + packed.len() + GCM_TAG);
    out.extend_from_slice(VAULT_MAGIC);
    out.extend_from_slice(&[codec, 0, 0, 0]);
    out.extend_from_slice(&key.kid());
    out.extend_from_slice(&salt);
    let aad = vault_aad(&out, tag);
    let (k, nonce) = derive(key.k(), &salt, VAULT_INFO)?;
    let ct = encrypt(&k, &nonce, &packed, &aad)?;
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Opens a vault ref body sealed for `tag`: E_SYNC_DAMAGED, or E_SYNC_KEY when another sync key
/// sealed it.
pub(crate) fn open_vault(key: &SyncKey, tag: &str, sealed: &[u8]) -> Result<Vec<u8>, SvcError> {
    if sealed.len() < VAULT_HEADER + GCM_TAG || sealed.len() > VAULT_BODY_MAX {
        return Err(damaged());
    }
    let header = sealed.get(..VAULT_HEADER).ok_or_else(damaged)?;
    if header.get(..4) != Some(VAULT_MAGIC.as_slice()) {
        return Err(damaged());
    }
    let codec = header.get(4).copied().unwrap_or(255);
    if codec == 2 {
        return Err(newer());
    }
    if codec > 1 || header.get(5..8) != Some([0u8, 0, 0].as_slice()) {
        return Err(damaged());
    }
    let kid = header.get(8..16).unwrap_or_default();
    if kid != key.kid().as_slice() {
        return Err(other_key(kid));
    }
    let salt = salt_of(header).ok_or_else(damaged)?;
    let aad = vault_aad(header, tag);
    let (k, nonce) = derive(key.k(), &salt, VAULT_INFO).map_err(|_| damaged())?;
    let ct = sealed.get(VAULT_HEADER..).unwrap_or_default();
    let plain = decrypt(&k, &nonce, ct, &aad).ok_or_else(damaged)?;
    match codec {
        1 => inflate(&plain, JSON_INFLATE_CAP).ok_or_else(damaged),
        _ => Ok(plain),
    }
}

// ---- unsaved buffers ------------------------------------------------------------------------

/// The one `buffers` record of an upload: its entries (and their origins) are cut from the end
/// until the record fits (≤ 64 buffers, ≤ 256 object ids, a body ≤ 65 536 characters).
pub(crate) fn fit_buffers(
    key: &SyncKey,
    dev: &str,
    tags: &[String],
    mut body: Body,
) -> Result<Body, String> {
    body.kind = "buffers".to_string();
    body.files.truncate(BUFFERS_MAX);
    loop {
        while body_objs(&body).len() > OBJS_MAX {
            body.files.pop();
        }
        let kept: BTreeSet<String> = body.files.iter().map(|f| f.path.clone()).collect();
        body.origins.retain(|p, _| kept.contains(p));
        let sealed = seal_record(key, dev, u64::MAX, tags, &body)?;
        if sealed.body.len() <= BODY_MAX {
            return Ok(body);
        }
        if body.files.is_empty() {
            return Err("the unsaved buffers do not fit in an upload record".to_string());
        }
        body.files.truncate(body.files.len() / 2);
    }
}

/// Packs file entries into sealed records of `kind` ("put" or "set", §5.8 step 3): each record
/// has at most 256 object ids and about 120 KiB of JSON, and a body over 65 536 characters is
/// split in two and sealed again. `base` gives `stream`, `repo`, `at` (and `set.scope`). The
/// records get `first_dseq`, `first_dseq + 1`, …; `first_dseq == 0` seals every record with
/// dseq 0 (the live path). A `set` gets one random id and its `part`/`parts`; an empty `set`
/// is one record without files (everything was reverted).
pub(crate) fn pack_records(
    key: &SyncKey,
    dev: &str,
    first_dseq: u64,
    tags: &[String],
    base: &Body,
    files: Vec<FileEntry>,
    kind: &str,
) -> Result<Vec<Sealed>, String> {
    let is_set = kind == "set";
    if files.is_empty() && !is_set {
        return Ok(Vec::new());
    }
    let scope = base.set.as_ref().map(|s| s.scope.as_str());
    let scope = scope.unwrap_or_default().to_string();
    let mut fitted: Vec<Vec<FileEntry>> = Vec::new();
    for group in greedy_groups(files) {
        fit_group(key, dev, tags, base, kind, &scope, group, &mut fitted)?;
    }
    if fitted.is_empty() {
        fitted.push(Vec::new());
    }
    let set_id = hex(&random_bytes::<8>()?);
    let parts = u32::try_from(fitted.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(fitted.len());
    for (n, group) in fitted.into_iter().enumerate() {
        let part = u32::try_from(n).unwrap_or(u32::MAX);
        let set = is_set.then(|| SetInfo {
            id: set_id.clone(),
            part,
            parts,
            scope: scope.clone(),
        });
        let body = record_body(base, kind, group, set);
        let mut dseq = 0;
        if first_dseq != 0 {
            dseq = first_dseq.saturating_add(n as u64);
        }
        let sealed = seal_record(key, dev, dseq, tags, &body)?;
        if sealed.body.len() > BODY_MAX {
            return Err("an upload record is too large".to_string());
        }
        out.push(sealed);
    }
    Ok(out)
}

/// A body of `kind` with `files`, the rest from `base`; its `got` is `base.got` at the paths of
/// `files` (each record carries the part of the map it lists, C5.1c).
fn record_body(base: &Body, kind: &str, files: Vec<FileEntry>, set: Option<SetInfo>) -> Body {
    let mut got = BTreeMap::new();
    for f in &files {
        if let Some(oid) = base.got.get(&f.path) {
            got.insert(f.path.clone(), oid.clone());
        }
    }
    Body {
        v: 1,
        kind: kind.to_string(),
        at: base.at,
        stream: base.stream.clone(),
        repo: base.repo.clone(),
        files,
        set,
        paths: Vec::new(),
        commits: None,
        origins: BTreeMap::new(),
        got,
    }
}

/// Keeps the first [`GOT_MAX`] paths of a `got` map.
fn trim_got(got: &mut BTreeMap<String, String>) {
    while got.len() > GOT_MAX {
        got.pop_last();
    }
}

/// A single record (the `bundle` of an upload) with its `got` cut to [`GOT_MAX`] paths, then
/// halved until the sealed body fits (C5.1c). The size does not depend on the device, dseq or
/// tags (they are only in the AAD).
pub(crate) fn fit_got(key: &SyncKey, mut body: Body) -> Result<Body, String> {
    trim_got(&mut body.got);
    loop {
        let sealed = seal_record(key, "", 0, &[], &body)?;
        if sealed.body.len() <= BODY_MAX || body.got.is_empty() {
            return Ok(body);
        }
        let keep = body.got.len() / 2;
        let all = std::mem::take(&mut body.got);
        body.got = all.into_iter().take(keep).collect();
    }
}

/// Greedy first cut: ≤ 256 distinct ids and ≤ 120 KiB of entry JSON per group.
fn greedy_groups(files: Vec<FileEntry>) -> Vec<Vec<FileEntry>> {
    let mut groups = Vec::new();
    let mut group: Vec<FileEntry> = Vec::new();
    let mut ids: BTreeSet<String> = BTreeSet::new();
    let mut size = 0usize;
    for f in files {
        let entry_ids = entry_ids(&f);
        let entry_size = serde_json::to_vec(&f).map(|v| v.len() + 1).unwrap_or(0);
        let new_ids = entry_ids.iter().filter(|id| !ids.contains(*id)).count();
        let full = ids.len() + new_ids > OBJS_MAX || size + entry_size > JSON_MAX;
        if full && !group.is_empty() {
            groups.push(std::mem::take(&mut group));
            ids.clear();
            size = 0;
        }
        ids.extend(entry_ids);
        size += entry_size;
        group.push(f);
    }
    if !group.is_empty() {
        groups.push(group);
    }
    groups
}

fn entry_ids(f: &FileEntry) -> Vec<String> {
    let mut out = f.objs.clone().unwrap_or_default();
    if let Some(objs) = f.base.as_ref().and_then(|b| b.objs.as_ref()) {
        out.extend(objs.iter().cloned());
    }
    out
}

/// Trial-seals a group (with the widest `set` numbers) and splits it in two while its body is
/// too large. The size does not depend on the dseq (it is only in the AAD).
#[allow(clippy::too_many_arguments)]
fn fit_group(
    key: &SyncKey,
    dev: &str,
    tags: &[String],
    base: &Body,
    kind: &str,
    scope: &str,
    group: Vec<FileEntry>,
    out: &mut Vec<Vec<FileEntry>>,
) -> Result<(), String> {
    let trial_set = (kind == "set").then(|| SetInfo {
        id: "0".repeat(16),
        part: u32::MAX,
        parts: u32::MAX,
        scope: scope.to_string(),
    });
    let body = record_body(base, kind, group.clone(), trial_set);
    let sealed = seal_record(key, dev, u64::MAX, tags, &body)?;
    if sealed.body.len() <= BODY_MAX {
        out.push(group);
        return Ok(());
    }
    if group.len() < 2 {
        return Err("one file entry does not fit in an upload record".to_string());
    }
    let mut first = group;
    let second = first.split_off(first.len() / 2);
    fit_group(key, dev, tags, base, kind, scope, first, out)?;
    fit_group(key, dev, tags, base, kind, scope, second, out)
}

// ---- receiver checks (§3.5) ------------------------------------------------------------------

/// Code points HFS+ ignores in names.
fn hfs_ignorable(c: char) -> bool {
    ('\u{200C}'..='\u{200F}').contains(&c)
        || ('\u{202A}'..='\u{202E}').contains(&c)
        || ('\u{206A}'..='\u{206F}').contains(&c)
        || c == '\u{FEFF}'
}

/// A name that is (or that Windows/macOS treat as) `.git`, or its NTFS 8.3 form `git~N`.
fn is_git_name(component: &str) -> bool {
    let cleaned: String = component.chars().filter(|c| !hfs_ignorable(*c)).collect();
    let lower = cleaned.to_lowercase();
    let trimmed = lower.trim_end_matches(['.', ' ']);
    if trimmed == ".git" {
        return true;
    }
    let Some(digits) = trimmed.strip_prefix("git~") else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// The receiver's path rules (untrusted input): '/'-separated, no empty, `.` or `..`
/// component, no NUL or other C0 control, no `\`, no leading `/`, ≤ 4096 bytes, and no
/// component at any depth that is a git directory name.
pub(crate) fn valid_path(p: &str) -> bool {
    if p.is_empty() || p.len() > 4096 || p.starts_with('/') {
        return false;
    }
    if p.chars().any(|c| c == '\\' || u32::from(c) < 0x20) {
        return false;
    }
    p.split('/')
        .all(|c| !c.is_empty() && c != "." && c != ".." && !is_git_name(c))
}

fn is_hex_len(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(is_lower_hex)
}

fn valid_oid(s: &str, hash: &str) -> bool {
    match hash {
        "sha256" => is_hex_len(s, 64),
        _ => is_hex_len(s, 40),
    }
}

fn valid_ids(ids: &[String], size: u64, chunk: u64) -> bool {
    let n_ok = ids.len() as u64 == chunk_count(size, chunk);
    n_ok && ids.iter().all(|id| is_hex_len(id, 64))
}

fn valid_chunk(chunk: Option<u64>) -> Option<u64> {
    chunk.filter(|c| (CHUNK_MIN..=LIVE_CHUNK).contains(c))
}

/// `^[0-9A-Za-z_-]{8,64}$`.
pub(crate) fn valid_machine(id: &str) -> bool {
    (8..=64).contains(&id.len()) && id.bytes().all(is_id_byte)
}

/// An editor origin (`buffer.put`'s rule): `^[A-Za-z0-9_-]{8,64}$`.
pub(crate) fn valid_origin(origin: &str) -> bool {
    (8..=64).contains(&origin.len()) && origin.bytes().all(is_id_byte)
}

/// A short display text from the network: no control characters, at most `max` characters.
pub(crate) fn clean_text(text: &str, max: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(max).collect()
}

fn valid_base(base: &BaseRef, chunk: Option<u64>, hash: &str) -> bool {
    if !valid_oid(&base.oid, hash) {
        return false;
    }
    let Some(objs) = &base.objs else {
        return true;
    };
    let Some(chunk) = valid_chunk(chunk) else {
        return false;
    };
    base.size <= FILE_MAX && valid_ids(objs, base.size, chunk)
}

/// One file entry passes the path and number checks (§3.5, RV28; also the website's edits).
pub(crate) fn valid_entry(f: &FileEntry, hash: &str) -> bool {
    if !valid_path(&f.path) {
        return false;
    }
    if let Some(base) = &f.base {
        if !valid_base(base, f.chunk, hash) {
            return false;
        }
    }
    match f.op.as_str() {
        "delete" => true,
        "put" => valid_content(f, hash),
        "rename" => {
            let orig_ok = f.orig.as_deref().is_some_and(valid_path);
            orig_ok && f.orig.as_deref() != Some(f.path.as_str()) && valid_content(f, hash)
        }
        _ => false,
    }
}

fn valid_content(f: &FileEntry, hash: &str) -> bool {
    let mode_ok = matches!(f.mode.as_deref(), Some("100644") | Some("100755"));
    let oid_ok = f.oid.as_deref().is_some_and(|o| valid_oid(o, hash));
    let (Some(size), Some(chunk), Some(objs)) = (f.size, valid_chunk(f.chunk), &f.objs) else {
        return false;
    };
    mode_ok && oid_ok && size <= FILE_MAX && valid_ids(objs, size, chunk)
}

fn valid_commits(c: &Commits, hash: &str) -> bool {
    let digest = c.id.strip_prefix("bundle:");
    let id_ok = digest.is_some_and(|h| is_hex_len(h, 64));
    let Some(chunk) = valid_chunk(Some(c.chunk)) else {
        return false;
    };
    let ref_ok = c.git_ref.strip_prefix("refs/heads/").is_some_and(|b| {
        !b.is_empty() && b.len() <= 250 && !b.chars().any(|ch| ch.is_control() || ch == ' ')
    });
    let subjects_ok = c.subjects.len() <= 20;
    id_ok
        && ref_ok
        && subjects_ok
        && c.size <= BUNDLE_MAX
        && valid_ids(&c.objs, c.size, chunk)
        && valid_oid(&c.base, hash)
        && valid_oid(&c.tip, hash)
}

/// Checks a decrypted body against its relay header (§3.5). `Err(reason)`: the record is
/// ignored. `Ok(dropped)`: invalid entries were removed; `dropped > 0` deserves a warning.
pub(crate) fn validate_body(body: &mut Body, header_objs: &[String]) -> Result<usize, String> {
    if body.v != 1 {
        return Err("made by another TermPocket version".to_string());
    }
    let listed: BTreeSet<&String> = header_objs.iter().collect();
    let own = body_objs(body);
    let mine: BTreeSet<&String> = own.iter().collect();
    if listed != mine {
        return Err("its object list does not match".to_string());
    }
    let s = &mut body.stream;
    let hash = body.repo.hash.clone();
    let stream_ok = valid_machine(&s.machine)
        && is_hex_len(&s.wt, 16)
        && !s.branch.is_empty()
        && s.branch.len() <= 255
        && !s.branch.chars().any(char::is_control)
        && (hash == "sha1" || hash == "sha256")
        && s.head.as_deref().is_none_or(|h| valid_oid(h, &hash));
    if !stream_ok {
        return Err("its stream is not valid".to_string());
    }
    s.name = clean_text(&s.name, 64);
    let upstream = s.upstream_oid.as_deref();
    if upstream.is_some_and(|o| !valid_oid(o, &hash)) {
        s.upstream_oid = None;
    }
    s.upstream = s.upstream.as_deref().map(|u| clean_text(u, 255));
    // 2.4 (C5.1, C5.1c): an invalid `prev` is cleared (the entry stays); `got` keeps the valid
    // pairs, at most GOT_MAX.
    for f in &mut body.files {
        if f.prev.as_deref().is_some_and(|p| !valid_oid(p, &hash)) {
            f.prev = None;
        }
    }
    body.got.retain(|p, o| valid_path(p) && valid_oid(o, &hash));
    trim_got(&mut body.got);
    let mut dropped = 0;
    match body.kind.as_str() {
        "put" | "set" => {
            let before = body.files.len();
            body.files.retain(|f| valid_entry(f, &hash));
            dropped += before - body.files.len();
        }
        "retract" => {
            let before = body.paths.len();
            body.paths.retain(|p| valid_path(p));
            dropped += before - body.paths.len();
        }
        "bundle" => {
            let commits = body.commits.as_ref();
            if commits.is_none_or(|c| !valid_commits(c, &hash)) {
                return Err("its commits are not valid".to_string());
            }
        }
        "buffers" => {
            let before = body.files.len();
            let put = |f: &FileEntry| f.op == "put" && valid_entry(f, &hash);
            body.files.retain(put);
            body.files.truncate(BUFFERS_MAX);
            dropped += before - body.files.len();
        }
        _ => return Err("of an unknown kind".to_string()),
    }
    let kept: BTreeSet<String> = body.files.iter().map(|f| f.path.clone()).collect();
    if body.kind != "buffers" {
        body.origins.clear();
    }
    let keep = |p: &String, o: &mut String| kept.contains(p) && valid_origin(o);
    body.origins.retain(keep);
    if body.kind == "set" {
        let set_ok = body.set.as_ref().is_some_and(|set| {
            let scope_ok = set.scope.is_empty() || valid_path(&set.scope);
            let parts_ok = (1..=10_000).contains(&set.parts) && set.part < set.parts;
            is_hex_len(&set.id, 16) && parts_ok && scope_ok
        });
        if !set_ok {
            return Err("its set is not valid".to_string());
        }
    }
    if let Some(c) = &mut body.commits {
        c.subjects = c.subjects.iter().map(|s| clean_text(s, 200)).collect();
    }
    Ok(dropped)
}

// ---- materialisation (§3.7) ------------------------------------------------------------------

/// What one computer offers for one checkout and branch, rebuilt from its records (stored in
/// `inbox.json`). `files` maps the top-relative path to the newest entry.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct StreamState {
    pub id: String,
    /// "server" or "live".
    pub source: String,
    /// The relay device id (`s_…`), or `live:<nonce>`.
    pub dev: String,
    pub machine: String,
    pub name: String,
    pub wt: String,
    pub branch: String,
    pub head: Option<String>,
    pub upstream: Option<String>,
    #[serde(rename = "upstreamOid")]
    pub upstream_oid: Option<String>,
    pub pushed: bool,
    pub hash: String,
    /// The relay tags of the newest record (rootTag first when both are present).
    pub tags: Vec<String>,
    /// The uploader's clock of the newest applied record.
    pub at: u64,
    /// The newest applied dseq (0 on the live path).
    pub dseq: u64,
    /// This computer's clock when the newest record arrived (hygiene; live dismissals).
    pub received: u64,
    pub files: BTreeMap<String, FileEntry>,
    pub commits: Option<Commits>,
    pub warning: Option<String>,
    /// Live path: object ids that were not received (their files are `expired`).
    pub missing: Vec<String>,
    /// Computed per receiving repository by `syncstore::streams_for` (RV22).
    #[serde(rename = "otherRemote")]
    pub other_remote: bool,
    /// The uploader's unsaved editors (its newest `buffers` record).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buffers: Option<StreamBuffers>,
    /// The record-level `got` (path → the oid the uploader last received from here; 2.4,
    /// C5.1c): a `bundle` record replaces it, `put` and `set` records add to it.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub got: BTreeMap<String, String>,
}

/// The unsaved buffers of a stream: top-relative path → entry (its content and base), and the
/// editor origin of each.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct StreamBuffers {
    /// The uploader's clock of the record.
    pub at: u64,
    pub files: BTreeMap<String, FileEntry>,
    pub origins: BTreeMap<String, String>,
}

/// The parts of one `set` received so far.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct PendingSet {
    pub stream: String,
    pub source: String,
    pub parts: u32,
    pub scope: String,
    pub got: BTreeMap<u32, Vec<FileEntry>>,
    /// The newest part (its header and body without files): the stream's metadata.
    pub dev: String,
    pub dseq: u64,
    pub tags: Vec<String>,
    pub meta: Body,
    /// When the first part arrived (this computer's clock).
    pub first: u64,
    /// The `got` of the parts received so far, merged (2.4).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub got_map: BTreeMap<String, String>,
}

/// A decrypted, validated record.
pub(crate) struct Incoming {
    pub dev: String,
    pub dseq: u64,
    pub tags: Vec<String>,
    pub body: Body,
}

/// The stream id of a body (server or live).
pub(crate) fn body_stream_id(source: &str, body: &Body) -> String {
    let s = &body.stream;
    stream_id(source, &s.machine, &s.wt, &s.branch)
}

/// Applies one record to its stream (records of a stream arrive in dseq order). Returns the
/// stream id when the stream changed.
pub(crate) fn apply_record(
    streams: &mut BTreeMap<String, StreamState>,
    pending: &mut BTreeMap<String, PendingSet>,
    rec: Incoming,
    source: &str,
    now: u64,
) -> Option<String> {
    let id = body_stream_id(source, &rec.body);
    if rec.body.kind == "set" {
        return buffer_set(streams, pending, rec, source, &id, now);
    }
    if rec.body.kind == "buffers" {
        return take_buffers(streams, rec, source, &id, now);
    }
    let stream = streams.entry(id.clone()).or_default();
    touch(stream, &id, source, &rec, now);
    let body = rec.body;
    match body.kind.as_str() {
        "put" => {
            for f in body.files {
                upsert(stream, f);
            }
            stream.got.extend(body.got);
        }
        "retract" => {
            for p in &body.paths {
                stream.files.remove(p);
            }
        }
        "bundle" => {
            stream.commits = body.commits;
            stream.got = body.got;
        }
        _ => {}
    }
    cap_files(stream);
    Some(id)
}

/// A `put`/`rename` entry replaces its path; a rename also removes `orig`.
fn upsert(stream: &mut StreamState, f: FileEntry) {
    if f.op == "rename" {
        if let Some(orig) = &f.orig {
            stream.files.remove(orig);
        }
    }
    stream.files.insert(f.path.clone(), f);
}

/// A `buffers` record replaces the stream's unsaved buffers. The stream's version (`at`, dseq)
/// stays as it was: dismissals and the auto-sync Get compare it for files and commits only.
fn take_buffers(
    streams: &mut BTreeMap<String, StreamState>,
    rec: Incoming,
    source: &str,
    id: &str,
    now: u64,
) -> Option<String> {
    let stream = streams.entry(id.to_string()).or_default();
    if stream.id.is_empty() {
        touch(stream, id, source, &rec, now);
    }
    let body = rec.body;
    let mut files = BTreeMap::new();
    for f in body.files {
        files.insert(f.path.clone(), f);
    }
    stream.buffers = Some(StreamBuffers {
        at: body.at,
        files,
        origins: body.origins,
    });
    Some(id.to_string())
}

/// The stream's metadata from the newest applied record.
fn touch(stream: &mut StreamState, id: &str, source: &str, rec: &Incoming, now: u64) {
    let body = &rec.body;
    let s = &body.stream;
    stream.id = id.to_string();
    stream.source = source.to_string();
    stream.dev = rec.dev.clone();
    stream.machine = s.machine.clone();
    stream.name = s.name.clone();
    stream.wt = s.wt.clone();
    stream.branch = s.branch.clone();
    stream.head = s.head.clone();
    stream.upstream = s.upstream.clone();
    stream.upstream_oid = s.upstream_oid.clone();
    stream.pushed = s.pushed;
    stream.hash = body.repo.hash.clone();
    stream.tags = rec.tags.clone();
    stream.at = body.at;
    stream.dseq = rec.dseq;
    stream.received = now;
}

/// Buffers a `set` part; when all parts are there, the set replaces every entry under its
/// scope at once.
fn buffer_set(
    streams: &mut BTreeMap<String, StreamState>,
    pending: &mut BTreeMap<String, PendingSet>,
    rec: Incoming,
    source: &str,
    id: &str,
    now: u64,
) -> Option<String> {
    let set = rec.body.set.clone()?;
    let entry = pending.entry(set.id.clone()).or_insert_with(|| PendingSet {
        stream: id.to_string(),
        source: source.to_string(),
        parts: set.parts,
        scope: set.scope.clone(),
        first: now,
        ..PendingSet::default()
    });
    if entry.stream != id || entry.parts != set.parts || entry.scope != set.scope {
        return None;
    }
    let mut meta = rec.body;
    let files = std::mem::take(&mut meta.files);
    entry.got.insert(set.part, files);
    entry.got_map.extend(std::mem::take(&mut meta.got));
    if rec.dseq >= entry.dseq || entry.dev.is_empty() {
        entry.dev = rec.dev;
        entry.dseq = rec.dseq;
        entry.tags = rec.tags;
        entry.meta = meta;
    }
    let complete = (0..entry.parts).all(|p| entry.got.contains_key(&p));
    if !complete {
        return None;
    }
    let done = pending.remove(&set.id)?;
    let stream = streams.entry(id.to_string()).or_default();
    let scope = done.scope.clone();
    stream.files.retain(|path, _| !under_scope(path, &scope));
    for (_, files) in done.got {
        for f in files {
            upsert(stream, f);
        }
    }
    stream.got.extend(done.got_map);
    let rec = Incoming {
        dev: done.dev,
        dseq: done.dseq,
        tags: done.tags,
        body: done.meta,
    };
    touch(stream, id, source, &rec, now);
    cap_files(stream);
    Some(id.to_string())
}

/// `path` is `scope` or inside it; every path is under the scope "".
pub(crate) fn under_scope(path: &str, scope: &str) -> bool {
    if scope.is_empty() || path == scope {
        return true;
    }
    let rest = path.strip_prefix(scope);
    rest.is_some_and(|rest| rest.starts_with('/'))
}

/// At most 5000 files per stream (the rest is dropped with a warning), and as many `got` paths.
fn cap_files(stream: &mut StreamState) {
    while stream.got.len() > STREAM_FILES_MAX {
        stream.got.pop_last();
    }
    if stream.files.len() <= STREAM_FILES_MAX {
        return;
    }
    let keys = stream.files.keys().skip(STREAM_FILES_MAX);
    let extra: Vec<String> = keys.cloned().collect();
    for path in extra {
        stream.files.remove(&path);
    }
    let (name, max) = (&stream.name, STREAM_FILES_MAX);
    let text = format!("{name} uploaded more than {max} files; only the first {max} are shown");
    stream.warning = Some(text);
}

/// Drops incomplete sets older than 10 minutes; their streams get a warning. True when one
/// was dropped.
pub(crate) fn expire_sets(
    streams: &mut BTreeMap<String, StreamState>,
    pending: &mut BTreeMap<String, PendingSet>,
    now: u64,
) -> bool {
    let old: Vec<String> = pending
        .iter()
        .filter(|(_, p)| now.saturating_sub(p.first) > SET_TTL_MS)
        .map(|(k, _)| k.clone())
        .collect();
    for set_id in &old {
        let Some(p) = pending.remove(set_id) else {
            continue;
        };
        if let Some(stream) = streams.get_mut(&p.stream) {
            let text = "an Upload all did not arrive completely; ask for it again";
            stream.warning = Some(text.to_string());
        }
    }
    !old.is_empty()
}

// ---- rollback check (§3.7, RV1) -------------------------------------------------------------

/// What the rollback check says about a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Seen {
    New,
    /// Already processed (possibly through another repository): skipped silently.
    Duplicate,
    /// An older record of a device that was not processed: ignored with a warning.
    Rollback,
}

/// The rollback check. `max` is `maxDseq[repoKey]` (dev → dseq); `seen` is the global
/// processed set (dev → `[dseq, at]`, ≤ 20 000 per dev, 31 days).
pub(crate) fn check_dseq(
    max: &mut BTreeMap<String, u64>,
    seen: &mut BTreeMap<String, Vec<[u64; 2]>>,
    dev: &str,
    dseq: u64,
    now: u64,
) -> Seen {
    let top = max.get(dev).copied().unwrap_or(0);
    let list = seen.entry(dev.to_string()).or_default();
    let processed = list.iter().any(|e| e.first() == Some(&dseq));
    if dseq <= top {
        if processed {
            return Seen::Duplicate;
        }
        return Seen::Rollback;
    }
    max.insert(dev.to_string(), dseq);
    if processed {
        return Seen::Duplicate;
    }
    list.retain(|e| now.saturating_sub(e.get(1).copied().unwrap_or(0)) <= SEEN_TTL_MS);
    list.push([dseq, now]);
    if list.len() > SEEN_MAX {
        list.sort_by_key(|e| e.first().copied().unwrap_or(0));
        let excess = list.len() - SEEN_MAX;
        list.drain(..excess);
    }
    Seen::New
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synckey::test_key;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn salt(start: u8) -> [u8; 16] {
        let mut s = [0u8; 16];
        for (i, b) in s.iter_mut().enumerate() {
            *b = start + i as u8;
        }
        s
    }

    const OBJ1: &str = "54504f3100000000bdf301efdecf499b101112131415161718191a1b1c1d1e1f\
                        00000000000000010000000000000006609628c2ffc6983cab47691eef9fcc4b1db8d58d08e4";
    const OBJ2: &str = "54504f3101000000bdf301efdecf499b303132333435363738393a3b3c3d3e3f\
                        000000000000000100000000000000186a04f91c27f4e137892afc2401b5cfd75816f12d5ed8260577218a";
    const REC: &str =
        "VFBSMQAAAAC98wHv3s9JmyAhIiMkJSYnKCkqKywtLi8M8C-aGNxVDytQbOgTVZO8-h-RhHv-QtS5\
                       cWvhytez1InhARnunOGxZVxUgdVobrjeyuaDHtORzUZd";
    const OID_A: &str = "ce013625030ba8dba906f756967f9e9ca394464a";
    const OID_B: &str = "38df49a8e0e8b97dcb77e25c48043be4c3b0ae7d";
    const DEV: &str = "s_000000000000000000000001";
    const ROOT_TAG: &str = "d70bb4348da240ef48f3c0c3697b9a99";

    #[test]
    fn object_vectors() {
        let key = test_key();
        let plan = plan_blob(&key, OID_A, 6, LIVE_CHUNK);
        let id = "881adfb53a25fe4e42e59c24ca087c0a6aa4f438372a93de9197a6267fb4b3e7";
        assert_eq!(plan.ids, vec![id.to_string()]);
        let (k, nonce) = derive(key.k(), &salt(0x10), OBJ_INFO).unwrap();
        let want = "1117db93702ef1c35b44e51aabc459b61b8331d95ea199e071c763f41c016688";
        assert_eq!(hex(&k), want);
        assert_eq!(hex(&nonce), "dc492902e9d7510fa59ed46a");
        let obj = seal_chunk_salted(&key, &plan, 0, b"hello\n", salt(0x10)).unwrap();
        assert_eq!(obj.len(), 70);
        assert_eq!(hex(&obj), OBJ1);
        assert_eq!(open_chunk(&key, &plan, 0, &obj).unwrap(), b"hello\n");
        let oid2 = "38df49a8e0e8b97dcb77e25c48043be4c3b0ae7d";
        let plan2 = plan_blob(&key, oid2, 24, LIVE_CHUNK);
        let id2 = "6a9bef07e8c0f723cc662932728c8bcbc80eed94df160b377d271f2b722b9b30";
        assert_eq!(plan2.ids, vec![id2.to_string()]);
        let obj2 = unhex(OBJ2);
        assert_eq!(obj2.len(), 75);
        let raw = open_chunk(&key, &plan2, 0, &obj2).unwrap();
        assert_eq!(raw, b"hello hello hello hello\n");
    }

    #[test]
    fn record_vector() {
        let key = test_key();
        let (k, nonce) = derive(key.k(), &salt(0x20), REC_INFO).unwrap();
        let want = "186fab142d6d96248848209ce09a85ccbf0c856b52acde64ccac06039fd3997d";
        assert_eq!(hex(&k), want);
        assert_eq!(hex(&nonce), "f50499bb0b90bcff72cbf4c7");
        let json = br#"{"v":1,"kind":"retract","paths":["a.txt"]}"#;
        let tags = vec![ROOT_TAG.to_string()];
        let body = seal_record_json(&key, DEV, 7, &tags, &[], json, salt(0x20)).unwrap();
        assert_eq!(body, REC);
        let line = RelayLine {
            seq: 1,
            dev: DEV.to_string(),
            dseq: 7,
            tags: tags.clone(),
            objs: Vec::new(),
            body: REC.to_string(),
        };
        let opened = open_record(&key, &line).unwrap();
        assert_eq!(opened.kind, "retract");
        assert_eq!(opened.paths, vec!["a.txt".to_string()]);
        // Any other dev, dseq, tags or objs in the AAD fails.
        let mut other = line.clone();
        other.dev = "s_000000000000000000000002".to_string();
        let e = open_record(&key, &other).unwrap_err();
        assert_eq!(e.code, "E_SYNC_DAMAGED");
        let mut other = line.clone();
        other.dseq = 8;
        assert!(open_record(&key, &other).is_err());
        let mut other = line.clone();
        other.tags = vec!["fbfa57677ef63f874b0136c646e75471".to_string()];
        assert!(open_record(&key, &other).is_err());
        let mut other = line.clone();
        other.objs = vec!["0".repeat(64)];
        assert!(open_record(&key, &other).is_err());
    }

    #[test]
    fn every_bit_of_an_object_matters() {
        let key = test_key();
        let plan = plan_blob(&key, OID_A, 6, LIVE_CHUNK);
        let obj = unhex(OBJ1);
        for byte in 0..obj.len() {
            for bit in [0x01u8, 0x80] {
                let mut bad = obj.clone();
                bad[byte] ^= bit;
                assert!(open_chunk(&key, &plan, 0, &bad).is_err(), "byte {byte}");
            }
        }
        // Another id in the AAD (the same chunk listed under another blob) fails.
        let other = plan_blob(&key, OID_B, 6, LIVE_CHUNK);
        let e = open_chunk(&key, &other, 0, &obj).unwrap_err();
        assert_eq!(e.code, "E_SYNC_DAMAGED");
    }

    #[test]
    fn object_header_checks() {
        let key = test_key();
        let plan = plan_blob(&key, OID_A, 6, LIVE_CHUNK);
        let obj = unhex(OBJ1);
        let mut codec2 = obj.clone();
        codec2[4] = 2;
        let e = open_chunk(&key, &plan, 0, &codec2).unwrap_err();
        assert!(e.message.contains("made by a newer TermPocket"));
        let mut flags = obj.clone();
        flags[5] = 1;
        let e = open_chunk(&key, &plan, 0, &flags).unwrap_err();
        assert_eq!(e.code, "E_SYNC_DAMAGED");
        let mut kid = obj.clone();
        kid[8..16].copy_from_slice(&[0; 8]);
        let e = open_chunk(&key, &plan, 0, &kid).unwrap_err();
        assert_eq!(e.code, "E_SYNC_KEY");
        assert!(open_chunk(&key, &plan, 0, &obj[..63]).is_err());
        // n = 0, i ≥ n, a wrong i, n or size.
        let mut n0 = obj.clone();
        n0[36..40].copy_from_slice(&0u32.to_be_bytes());
        assert!(open_chunk(&key, &plan, 0, &n0).is_err());
        let mut i1 = obj.clone();
        i1[32..36].copy_from_slice(&1u32.to_be_bytes());
        assert!(open_chunk(&key, &plan, 0, &i1).is_err());
        assert!(open_chunk(&key, &plan, 1, &obj).is_err());
        let wrong_size = BlobPlan {
            size: 7,
            ..plan.clone()
        };
        assert!(open_chunk(&key, &wrong_size, 0, &obj).is_err());
        let two = BlobPlan {
            ids: vec![plan.ids[0].clone(), "1".repeat(64)],
            ..plan.clone()
        };
        assert!(open_chunk(&key, &two, 0, &obj).is_err());
    }

    #[test]
    fn inflate_overrun_is_refused() {
        let key = test_key();
        // A chunk that promises 10 bytes but inflates to 24.
        let promised = plan_blob(&key, "a".repeat(40).as_str(), 10, LIVE_CHUNK);
        let deflated = deflate(&[b'x'; 24]).unwrap();
        let mut header = Vec::new();
        header.extend_from_slice(OBJ_MAGIC);
        header.extend_from_slice(&[1, 0, 0, 0]);
        header.extend_from_slice(&key.kid());
        header.extend_from_slice(&salt(0x40));
        header.extend_from_slice(&0u32.to_be_bytes());
        header.extend_from_slice(&1u32.to_be_bytes());
        header.extend_from_slice(&10u64.to_be_bytes());
        let mut aad = header.clone();
        aad.extend_from_slice(promised.ids[0].as_bytes());
        let (k, nonce) = derive(key.k(), &salt(0x40), OBJ_INFO).unwrap();
        let mut obj = header;
        obj.extend(encrypt(&k, &nonce, &deflated, &aad).unwrap());
        let e = open_chunk(&key, &promised, 0, &obj).unwrap_err();
        assert_eq!(e.code, "E_SYNC_DAMAGED");
    }

    #[test]
    fn chunk_plans() {
        let key = test_key();
        let c = LIVE_CHUNK;
        let o = "b".repeat(40);
        let sizes = [(0, 1), (1, 1), (c, 1), (c + 1, 2), (8 * 1024 * 1024, 9)];
        for (size, n) in sizes {
            let plan = plan_blob(&key, &o, size, c);
            assert_eq!(plan.ids.len(), n, "size {size}");
            let distinct: BTreeSet<&String> = plan.ids.iter().collect();
            assert_eq!(distinct.len(), n);
        }
        let plan = plan_blob(&key, &o, c + 1, c);
        assert_eq!(chunk_len(&plan, 0), c);
        assert_eq!(chunk_len(&plan, 1), 1);
        // Round trip with random salts, compressible and not.
        let data: Vec<u8> = (0..c + 1).map(|i| (i % 7) as u8).collect();
        let first = seal_chunk(&key, &plan, 0, &data[..c as usize]).unwrap();
        let again = seal_chunk(&key, &plan, 0, &data[..c as usize]).unwrap();
        assert_ne!(first, again, "a fresh salt each time");
        assert_eq!(first[4], 1, "deflated");
        let got = open_chunk(&key, &plan, 0, &first).unwrap();
        assert_eq!(got, &data[..c as usize]);
        let last = seal_chunk(&key, &plan, 1, &data[c as usize..]).unwrap();
        let got = open_chunk(&key, &plan, 1, &last).unwrap();
        assert_eq!(got, &data[c as usize..]);
        assert!(seal_chunk(&key, &plan, 1, &data[..2]).is_err());
        assert!(seal_chunk(&key, &plan, 2, b"x").is_err());
        let empty = plan_blob(&key, &o, 0, c);
        let sealed = seal_chunk(&key, &empty, 0, b"").unwrap();
        assert_eq!(open_chunk(&key, &empty, 0, &sealed).unwrap(), b"");
    }

    fn stream_info(branch: &str) -> StreamInfo {
        StreamInfo {
            machine: "01JF0000000000000000000000".to_string(),
            name: "LAPTOP-A".to_string(),
            wt: "8137a7268401bf52".to_string(),
            branch: branch.to_string(),
            head: Some("c".repeat(40)),
            upstream: None,
            upstream_oid: None,
            pushed: false,
        }
    }

    fn base_body(kind: &str) -> Body {
        Body {
            v: 1,
            kind: kind.to_string(),
            at: 1_766_491_234_567,
            stream: stream_info("main"),
            repo: RepoInfo {
                hash: "sha1".to_string(),
            },
            ..Body::default()
        }
    }

    fn put_entry(key: &SyncKey, path: &str, size: u64) -> FileEntry {
        let h: String = hex(path.as_bytes()).chars().take(40).collect();
        let oid = format!("{h:0>40}");
        let plan = plan_blob(key, &oid, size, LIVE_CHUNK);
        FileEntry {
            path: path.to_string(),
            op: "put".to_string(),
            orig: None,
            mode: Some("100644".to_string()),
            oid: Some(oid.clone()),
            size: Some(size),
            chunk: Some(LIVE_CHUNK),
            objs: Some(plan.ids),
            base: None,
            prev: None,
        }
    }

    fn with_base(key: &SyncKey, mut f: FileEntry, size: u64) -> FileEntry {
        let oid = "e".repeat(40);
        let plan = plan_blob(key, &format!("{oid}{}", f.path), size, LIVE_CHUNK);
        f.base = Some(BaseRef {
            oid,
            size,
            objs: Some(plan.ids),
        });
        f
    }

    fn open_all(key: &SyncKey, sealed: &[Sealed]) -> Vec<Body> {
        sealed
            .iter()
            .map(|s| {
                let line = RelayLine {
                    seq: 0,
                    dev: DEV.to_string(),
                    dseq: s.dseq,
                    tags: s.tags.clone(),
                    objs: s.objs.clone(),
                    body: s.body.clone(),
                };
                open_record(key, &line).unwrap()
            })
            .collect()
    }

    #[test]
    fn records_round_trip_and_bind_their_header() {
        let key = test_key();
        let mut body = base_body("put");
        let entry = with_base(&key, put_entry(&key, "src/app.js", 1234), 999);
        body.files.push(entry);
        let tags = vec![
            ROOT_TAG.to_string(),
            "fbfa57677ef63f874b0136c646e75471".to_string(),
        ];
        let sealed = seal_record(&key, DEV, 42, &tags, &body).unwrap();
        assert_eq!(sealed.objs.len(), 2);
        let opened = open_all(&key, std::slice::from_ref(&sealed));
        assert_eq!(opened[0], body);
        let line = RelayLine {
            seq: 0,
            dev: DEV.to_string(),
            dseq: 42,
            tags: vec![tags[1].clone(), tags[0].clone()],
            objs: sealed.objs.clone(),
            body: sealed.body.clone(),
        };
        assert!(open_record(&key, &line).is_err(), "tag order is bound");
        let mut swapped = sealed.objs.clone();
        swapped.reverse();
        let line = RelayLine {
            tags: tags.clone(),
            objs: swapped,
            ..line
        };
        assert!(open_record(&key, &line).is_err(), "objs are bound");
    }

    #[test]
    fn packing_keeps_records_small() {
        let key = test_key();
        let tags = vec![ROOT_TAG.to_string()];
        let files: Vec<FileEntry> = (0..2000)
            .map(|i| put_entry(&key, &format!("src/dir{}/file-{i}.txt", i % 37), 100))
            .collect();
        let sealed = pack_records(&key, DEV, 100, &tags, &base_body("set"), files, "set").unwrap();
        assert!(sealed.len() > 1);
        let mut total = 0;
        for (n, s) in sealed.iter().enumerate() {
            assert!(s.body.len() <= BODY_MAX);
            assert!(s.objs.len() <= OBJS_MAX);
            assert_eq!(s.dseq, 100 + n as u64);
        }
        let bodies = open_all(&key, &sealed);
        let set_id = bodies[0].set.as_ref().unwrap().id.clone();
        for (n, b) in bodies.iter().enumerate() {
            let set = b.set.as_ref().unwrap();
            assert_eq!(set.id, set_id);
            assert_eq!(set.part as usize, n);
            assert_eq!(set.parts as usize, sealed.len());
            total += b.files.len();
        }
        assert_eq!(total, 2000);
        // 14 files of 8 MiB with 8 MiB bases: 252 ids.
        let big: Vec<FileEntry> = (0..14)
            .map(|i| {
                let f = put_entry(&key, &format!("big{i}.bin"), 8 * 1024 * 1024);
                with_base(&key, f, 8 * 1024 * 1024)
            })
            .collect();
        let sealed = pack_records(&key, DEV, 7, &tags, &base_body("put"), big, "put").unwrap();
        for s in &sealed {
            assert!(s.body.len() <= BODY_MAX);
            assert!(s.objs.len() <= OBJS_MAX);
        }
        let files: usize = open_all(&key, &sealed).iter().map(|b| b.files.len()).sum();
        assert_eq!(files, 14);
        // The live path: every record has dseq 0; an empty set is one record.
        let base = base_body("set");
        let empty = pack_records(&key, "live:x", 0, &tags, &base, Vec::new(), "set");
        let empty = empty.unwrap();
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].dseq, 0);
        assert!(
            pack_records(&key, DEV, 1, &tags, &base_body("put"), Vec::new(), "put")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn path_rules() {
        for good in [
            "a.txt",
            "src/app.js",
            "a/.gitignore",
            "a/.github/x",
            "git~x/y",
            "a b/c",
        ] {
            assert!(valid_path(good), "{good}");
        }
        let bad = [
            "",
            "/a",
            "a//b",
            "a/./b",
            "../x",
            "a/..",
            "a\\b",
            "x\ry",
            "x\ny",
            "a\0b",
            ".git/config",
            "a/.git/hooks/x",
            ".GIT/config",
            ".git./x",
            ".git /x",
            "GIT~1/x",
            "a/git~12/x",
            "a/.g\u{200c}it/x",
            "\u{feff}.git/x",
            "sub/.Git",
        ];
        for p in bad {
            assert!(!valid_path(p), "{p:?}");
        }
        assert!(!valid_path(&"a".repeat(4097)));
    }

    #[test]
    fn number_checks_drop_entries() {
        let key = test_key();
        let mut body = base_body("put");
        let good = put_entry(&key, "ok.txt", 10);
        let mut chunk1 = put_entry(&key, "chunk.txt", 10);
        chunk1.chunk = Some(1);
        let mut huge = put_entry(&key, "huge.txt", 10);
        huge.size = Some(9 * 1024 * 1024);
        let mut count = put_entry(&key, "count.txt", 10);
        count.objs = Some(vec!["a".repeat(64), "b".repeat(64)]);
        let mut mode = put_entry(&key, "mode.txt", 10);
        mode.mode = Some("120000".to_string());
        let mut hostile = put_entry(&key, "a/.git/hooks/x", 10);
        hostile.path = "a/.git/hooks/x".to_string();
        body.files = vec![good.clone(), chunk1, huge, count, mode, hostile];
        let objs = body_objs(&body);
        assert_eq!(validate_body(&mut body, &objs).unwrap(), 5);
        assert_eq!(body.files, vec![good]);
        // The header must list exactly the body's ids.
        let mut body = base_body("put");
        body.files = vec![put_entry(&key, "x.txt", 10)];
        assert!(validate_body(&mut body, &[]).is_err());
        // A bundle under refs/tags is refused.
        let mut body = base_body("bundle");
        let plan = plan_blob(&key, &format!("bundle:{}", "f".repeat(64)), 100, LIVE_CHUNK);
        body.commits = Some(Commits {
            id: format!("bundle:{}", "f".repeat(64)),
            size: 100,
            chunk: LIVE_CHUNK,
            objs: plan.ids.clone(),
            base: "a".repeat(40),
            tip: "b".repeat(40),
            git_ref: "refs/tags/x".to_string(),
            count: 2,
            subjects: vec!["Fix\u{7}login".to_string()],
        });
        assert!(validate_body(&mut body.clone(), &plan.ids).is_err());
        if let Some(c) = &mut body.commits {
            c.git_ref = "refs/heads/feature/x".to_string();
        }
        assert_eq!(validate_body(&mut body, &plan.ids).unwrap(), 0);
        assert_eq!(body.commits.unwrap().subjects, vec!["Fixlogin".to_string()]);
        // A bad stream or version ignores the whole record.
        let mut body = base_body("retract");
        body.paths = vec!["a.txt".to_string(), "../x".to_string()];
        assert_eq!(validate_body(&mut body.clone(), &[]).unwrap(), 1);
        body.stream.wt = "nothex".to_string();
        assert!(validate_body(&mut body, &[]).is_err());
    }

    fn incoming(dseq: u64, body: Body) -> Incoming {
        Incoming {
            dev: DEV.to_string(),
            dseq,
            tags: vec![ROOT_TAG.to_string()],
            body,
        }
    }

    type Streams = BTreeMap<String, StreamState>;
    type Pending = BTreeMap<String, PendingSet>;

    fn paths(streams: &Streams) -> Vec<String> {
        let stream = streams.values().next().unwrap();
        stream.files.keys().cloned().collect()
    }

    #[test]
    fn puts_retracts_and_renames() {
        let key = test_key();
        let (mut streams, mut pending) = (Streams::new(), Pending::new());
        let mut put = base_body("put");
        put.files = vec![put_entry(&key, "a.txt", 1), put_entry(&key, "old.txt", 1)];
        let id = apply_record(&mut streams, &mut pending, incoming(1, put), "server", 5);
        let mut put = base_body("put");
        put.files = vec![put_entry(&key, "b.txt", 1)];
        apply_record(&mut streams, &mut pending, incoming(2, put), "server", 6);
        let mut retract = base_body("retract");
        retract.paths = vec!["a.txt".to_string()];
        let rec = incoming(3, retract);
        apply_record(&mut streams, &mut pending, rec, "server", 7);
        let mut rename = base_body("put");
        let mut entry = put_entry(&key, "new.txt", 1);
        entry.op = "rename".to_string();
        entry.orig = Some("old.txt".to_string());
        rename.files = vec![entry];
        apply_record(&mut streams, &mut pending, incoming(4, rename), "server", 8);
        assert_eq!(paths(&streams), vec!["b.txt", "new.txt"]);
        let stream = streams.get(&id.unwrap()).unwrap();
        assert_eq!(stream.dseq, 4);
        assert_eq!(stream.received, 8);
        assert_eq!(stream.name, "LAPTOP-A");
        assert_eq!(stream.id, "27849e3a443d31b7");
    }

    fn set_part(key: &SyncKey, part: u32, parts: u32, scope: &str, files: &[&str]) -> Body {
        let mut body = base_body("set");
        body.set = Some(SetInfo {
            id: "0123456789abcdef".to_string(),
            part,
            parts,
            scope: scope.to_string(),
        });
        body.files = files.iter().map(|p| put_entry(key, p, 1)).collect();
        body
    }

    #[test]
    fn sets_apply_when_complete() {
        let key = test_key();
        let (mut streams, mut pending) = (Streams::new(), Pending::new());
        let mut put = base_body("put");
        put.files = vec![
            put_entry(&key, "keep/x.txt", 1),
            put_entry(&key, "src/gone.txt", 1),
        ];
        apply_record(&mut streams, &mut pending, incoming(1, put), "server", 1);
        let p2 = set_part(&key, 2, 3, "src", &["src/c.txt"]);
        let p0 = set_part(&key, 0, 3, "src", &["src/a.txt"]);
        let p1 = set_part(&key, 1, 3, "src", &["src/b.txt"]);
        assert!(apply_record(&mut streams, &mut pending, incoming(4, p2), "server", 2).is_none());
        assert!(apply_record(&mut streams, &mut pending, incoming(2, p0), "server", 3).is_none());
        assert_eq!(paths(&streams), vec!["keep/x.txt", "src/gone.txt"]);
        assert!(apply_record(&mut streams, &mut pending, incoming(3, p1), "server", 4).is_some());
        let want = vec!["keep/x.txt", "src/a.txt", "src/b.txt", "src/c.txt"];
        assert_eq!(paths(&streams), want);
        assert!(pending.is_empty());
        assert_eq!(streams.values().next().unwrap().dseq, 4);
        // An incomplete set is dropped after 10 minutes.
        let lone = set_part(&key, 0, 2, "", &["z.txt"]);
        let rec = incoming(9, lone);
        apply_record(&mut streams, &mut pending, rec, "server", 1000);
        assert!(!expire_sets(&mut streams, &mut pending, 1000 + SET_TTL_MS));
        assert!(expire_sets(&mut streams, &mut pending, 1001 + SET_TTL_MS));
        assert!(pending.is_empty());
        assert!(streams.values().next().unwrap().warning.is_some());
        assert_eq!(paths(&streams), want);
        // A whole-repository set replaces everything.
        let all = set_part(&key, 0, 1, "", &["only.txt"]);
        let rec = incoming(10, all);
        apply_record(&mut streams, &mut pending, rec, "server", 2000);
        assert_eq!(paths(&streams), vec!["only.txt"]);
    }

    #[test]
    fn rollback_check() {
        let mut seen = BTreeMap::new();
        let (mut x, mut y) = (BTreeMap::new(), BTreeMap::new());
        assert_eq!(check_dseq(&mut x, &mut seen, DEV, 7, 1), Seen::New);
        assert_eq!(check_dseq(&mut x, &mut seen, DEV, 7, 1), Seen::Duplicate);
        assert_eq!(check_dseq(&mut x, &mut seen, DEV, 5, 1), Seen::Rollback);
        // The same device's dseq 5 for another repository is new (RV1).
        assert_eq!(check_dseq(&mut y, &mut seen, DEV, 5, 1), Seen::New);
        assert_eq!(check_dseq(&mut y, &mut seen, DEV, 7, 1), Seen::Duplicate);
        // A repository whose tags changed starts again from 0: everything is a duplicate.
        let mut z = BTreeMap::new();
        assert_eq!(check_dseq(&mut z, &mut seen, DEV, 5, 1), Seen::Duplicate);
        assert_eq!(check_dseq(&mut z, &mut seen, DEV, 7, 1), Seen::Duplicate);
        assert_eq!(check_dseq(&mut z, &mut seen, DEV, 8, 1), Seen::New);
        assert_eq!(z.get(DEV), Some(&8));
        // Old entries leave the processed set.
        let later = 2 + SEEN_TTL_MS;
        assert_eq!(check_dseq(&mut x, &mut seen, DEV, 9, later), Seen::New);
        assert_eq!(seen.get(DEV).unwrap().len(), 1);
    }

    const VAULT: &str = "5450563100000000bdf301efdecf499b404142434445464748494a4b4c4d4e4f\
                         fd3c016e090f661c9ea597b007d134f3a9316201972ecb";

    #[test]
    fn vault_vector_and_binding() {
        let key = test_key();
        let tag = key.vault_tag("catalog\n01JF0000000000000000000000");
        assert_eq!(tag, "020b2cd344c0ebd4363953750b7bfcc2");
        let sealed = seal_vault_salted(&key, &tag, b"{\"v\":1}", salt(0x40)).unwrap();
        assert_eq!(sealed.len(), 55);
        assert_eq!(hex(&sealed), VAULT);
        assert_eq!(open_vault(&key, &tag, &sealed).unwrap(), b"{\"v\":1}");
        // Another tag, a changed byte, a short body: not opened.
        let other = key.vault_tag("shelfidx\n01JF0000000000000000000000");
        let e = open_vault(&key, &other, &sealed).unwrap_err();
        assert_eq!(e.code, "E_SYNC_DAMAGED");
        for byte in [4, 20, 40, 54] {
            let mut bad = sealed.clone();
            bad[byte] ^= 1;
            assert!(open_vault(&key, &tag, &bad).is_err(), "byte {byte}");
        }
        assert!(open_vault(&key, &tag, &sealed[..47]).is_err());
        // Another sync key.
        let mut kid = sealed.clone();
        kid[8] ^= 0xff;
        assert_eq!(open_vault(&key, &tag, &kid).unwrap_err().code, "E_SYNC_KEY");
        let mut codec = sealed.clone();
        codec[4] = 2;
        let e = open_vault(&key, &tag, &codec).unwrap_err();
        assert!(e.message.contains("newer TermPocket"));
        // A larger body is deflated, with a fresh salt each time.
        let big = b"{\"name\":\"repo\",\"branch\":\"main\"},".repeat(200);
        let a = seal_vault(&key, &tag, &big).unwrap();
        let b = seal_vault(&key, &tag, &big).unwrap();
        assert_ne!(a, b);
        assert_eq!(a[4], 1);
        assert!(a.len() < big.len());
        assert_eq!(open_vault(&key, &tag, &a).unwrap(), big);
        assert_eq!(open_vault(&key, &tag, &b).unwrap(), big);
    }

    #[test]
    fn buffers_records_round_trip() {
        let key = test_key();
        let mut body = base_body("buffers");
        let mut entry = put_entry(&key, "src/app.js", 1234);
        entry.base = Some(BaseRef {
            oid: "e".repeat(40),
            size: 1000,
            objs: None,
        });
        body.files.push(entry.clone());
        body.files.push(put_entry(&key, "../bad", 5));
        let origin = "origin-1234".to_string();
        for p in ["src/app.js", "gone.txt"] {
            body.origins.insert(p.to_string(), origin.clone());
        }
        let tags = vec![ROOT_TAG.to_string()];
        let fitted = fit_buffers(&key, DEV, &tags, body).unwrap();
        assert_eq!(fitted.kind, "buffers");
        assert_eq!(fitted.files.len(), 2);
        assert_eq!(fitted.origins.len(), 1, "only the origins of its files");
        let sealed = seal_record(&key, DEV, 7, &tags, &fitted).unwrap();
        let mut opened = open_all(&key, std::slice::from_ref(&sealed)).remove(0);
        assert_eq!(opened, fitted);
        assert_eq!(validate_body(&mut opened, &sealed.objs).unwrap(), 1);
        assert_eq!(opened.files, vec![entry.clone()]);
        let mut streams: Streams = BTreeMap::new();
        let mut pending: Pending = BTreeMap::new();
        let rec = incoming(7, opened);
        let id = apply_record(&mut streams, &mut pending, rec, "server", 5).unwrap();
        let st = streams.get(&id).unwrap();
        let buffers = st.buffers.clone().unwrap();
        assert_eq!(buffers.files.get("src/app.js"), Some(&entry));
        assert_eq!(buffers.origins.get("src/app.js"), Some(&origin));
        assert!(st.files.is_empty(), "buffers are not files");
        let at = st.at;
        // A newer snapshot without buffers clears them; the stream's version stays.
        let mut empty = base_body("buffers");
        empty.at += 10;
        validate_body(&mut empty, &[]).unwrap();
        let again = apply_record(&mut streams, &mut pending, incoming(8, empty), "server", 6);
        assert_eq!(again.as_deref(), Some(id.as_str()));
        let st = streams.get(&id).unwrap();
        assert!(st.buffers.as_ref().unwrap().files.is_empty());
        assert_eq!(st.at, at);
        // Too many buffers are cut to fit one record.
        let mut many = base_body("buffers");
        for i in 0..80 {
            many.files.push(put_entry(&key, &format!("f{i}.txt"), 10));
        }
        let fitted = fit_buffers(&key, DEV, &tags, many).unwrap();
        assert_eq!(fitted.files.len(), BUFFERS_MAX);
        // Other kinds carry no origins.
        let mut put = base_body("put");
        put.origins.insert("a.txt".to_string(), origin);
        validate_body(&mut put, &[]).unwrap();
        assert!(put.origins.is_empty());
        // Old inbox files (without buffers) still load.
        let old: StreamState = serde_json::from_str("{\"id\":\"x\"}").unwrap();
        assert!(old.buffers.is_none());
    }

    /// `path → c × 40` for each pair.
    fn got_of(pairs: &[(&str, char)]) -> BTreeMap<String, String> {
        let each = |(p, c): &(&str, char)| (p.to_string(), c.to_string().repeat(40));
        pairs.iter().map(each).collect()
    }

    /// A restore entry (C5.4): a put of `path` over the base the last set listed, which was not
    /// uploaded again (`objs: null`, `size` present for 2.3 readers).
    fn restore_put(key: &SyncKey, path: &str) -> FileEntry {
        let mut f = put_entry(key, path, 10);
        f.base = Some(BaseRef {
            oid: "d".repeat(40),
            size: 7,
            objs: None,
        });
        f
    }

    /// The restore entry of a file gone from the work tree: a delete over the listed base.
    fn restore_delete(key: &SyncKey, path: &str) -> FileEntry {
        let mut f = restore_put(key, path);
        f.op = "delete".to_string();
        (f.mode, f.oid, f.size) = (None, None, None);
        (f.chunk, f.objs) = (None, None);
        f
    }

    /// E7: an invalid `prev` is cleared and its entry kept; restore entries pass; `got` keeps
    /// valid pairs; a 2.3 body (no `prev`, no `got`) still parses and writes neither.
    #[test]
    fn prev_and_got_are_checked_and_old_bodies_parse() {
        let key = test_key();
        let mut body = base_body("put");
        let mut bad = put_entry(&key, "bad-prev.txt", 10);
        bad.prev = Some("not an oid".to_string());
        let mut good = put_entry(&key, "good-prev.txt", 10);
        good.prev = Some("a".repeat(40));
        let restored = restore_put(&key, "restored.txt");
        let gone = restore_delete(&key, "gone.txt");
        body.files = vec![bad, good.clone(), restored.clone(), gone.clone()];
        body.got = got_of(&[("good-prev.txt", 'b'), ("../x", 'b')]);
        body.got.insert("short.txt".to_string(), "b".repeat(39));
        let objs = body_objs(&body);
        assert_eq!(validate_body(&mut body, &objs).unwrap(), 0);
        assert_eq!(body.files.len(), 4, "no entry is dropped for its prev");
        assert_eq!(body.files[0].prev, None);
        assert_eq!(body.files[0].path, "bad-prev.txt");
        assert_eq!(body.files[1], good);
        assert_eq!(body.files[2], restored);
        assert_eq!(body.files[3], gone);
        assert_eq!(body.got, got_of(&[("good-prev.txt", 'b')]));
        // At most GOT_MAX paths.
        let mut many = base_body("bundle");
        for i in 0..GOT_MAX + 5 {
            many.got.insert(format!("f{i:05}.txt"), "c".repeat(40));
        }
        let plan = plan_blob(&key, &format!("bundle:{}", "f".repeat(64)), 100, LIVE_CHUNK);
        many.commits = Some(Commits {
            id: format!("bundle:{}", "f".repeat(64)),
            size: 100,
            chunk: LIVE_CHUNK,
            objs: plan.ids.clone(),
            base: "a".repeat(40),
            tip: "b".repeat(40),
            git_ref: "refs/heads/main".to_string(),
            count: 1,
            subjects: Vec::new(),
        });
        validate_body(&mut many, &plan.ids).unwrap();
        assert_eq!(many.got.len(), GOT_MAX);
        // A 2.3 body.
        let old = json!({"v": 1, "kind": "put", "files": [
            {"path": "a.txt", "op": "delete", "base": {"oid": OID_A, "size": 3, "objs": null}}
        ]});
        let parsed: Body = serde_json::from_value(old).unwrap();
        assert_eq!(parsed.files[0].prev, None);
        assert!(parsed.got.is_empty());
        let text = serde_json::to_string(&parsed).unwrap();
        let new_fields = text.contains("\"prev\"") || text.contains("\"got\"");
        assert!(!new_fields, "{text}");
    }

    /// The 2.3 base: no serde defaults (`size` is required).
    #[derive(serde::Deserialize)]
    struct OldBase {
        oid: String,
        size: u64,
        objs: Option<Vec<String>>,
    }

    /// A 2.3 file entry: no `prev`.
    #[derive(serde::Deserialize)]
    struct OldEntry {
        path: String,
        op: String,
        #[serde(default)]
        oid: Option<String>,
        #[serde(default)]
        base: Option<OldBase>,
    }

    /// A 2.3 body: no `got`.
    #[derive(serde::Deserialize)]
    struct OldBody {
        kind: String,
        #[serde(default)]
        files: Vec<OldEntry>,
    }

    /// E7b: a 2.3-shaped reader parses a 2.4 body with restore entries, `prev` and `got`.
    #[test]
    fn a_2_3_reader_parses_restore_entries_prev_and_got() {
        let key = test_key();
        let mut body = base_body("set");
        body.set = Some(SetInfo {
            id: "0123456789abcdef".to_string(),
            part: 0,
            parts: 1,
            scope: String::new(),
        });
        let mut changed = with_base(&key, put_entry(&key, "a.txt", 10), 5);
        changed.prev = Some(OID_B.to_string());
        let restored = restore_put(&key, "b.txt");
        let gone = restore_delete(&key, "c.txt");
        body.files = vec![changed, restored, gone];
        body.got = got_of(&[("a.txt", 'e')]);
        let sealed = seal_record(&key, DEV, 3, &[ROOT_TAG.to_string()], &body).unwrap();
        let opened = open_all(&key, std::slice::from_ref(&sealed)).remove(0);
        assert_eq!(opened, body);
        let text = serde_json::to_string(&body).unwrap();
        let old: OldBody = serde_json::from_str(&text).unwrap();
        assert_eq!(old.kind, "set");
        assert_eq!(old.files.len(), 3);
        for (o, f) in old.files.iter().zip(&body.files) {
            assert_eq!((&o.path, &o.op, &o.oid), (&f.path, &f.op, &f.oid));
            let seen = o.base.as_ref();
            let seen = seen.map(|b| (b.oid.clone(), b.size, b.objs.clone()));
            let want = f.base.as_ref();
            let want = want.map(|b| (b.oid.clone(), b.size, b.objs.clone()));
            assert_eq!(seen, want);
        }
    }

    /// C5.1c: a bundle record replaces a stream's `got`, put and set records add to it (every
    /// part of a set); each packed record carries the `got` of its own files; `fit_got` cuts a
    /// map that does not fit.
    #[test]
    fn record_got_reaches_the_stream() {
        let key = test_key();
        let (mut streams, mut pending) = (Streams::new(), Pending::new());
        let mut bundle = base_body("bundle");
        bundle.got = got_of(&[("a.txt", 'a'), ("old.txt", 'a')]);
        let id = apply_record(&mut streams, &mut pending, incoming(1, bundle), "server", 1);
        let id = id.unwrap();
        let mut put = base_body("put");
        put.files = vec![put_entry(&key, "b.txt", 1)];
        put.got = got_of(&[("b.txt", 'b')]);
        apply_record(&mut streams, &mut pending, incoming(2, put), "server", 2);
        let want = got_of(&[("a.txt", 'a'), ("b.txt", 'b'), ("old.txt", 'a')]);
        assert_eq!(streams[&id].got, want);
        let mut bundle = base_body("bundle");
        bundle.got = got_of(&[("a.txt", 'c')]);
        apply_record(&mut streams, &mut pending, incoming(3, bundle), "server", 3);
        assert_eq!(streams[&id].got, got_of(&[("a.txt", 'c')]));
        let mut p1 = set_part(&key, 1, 2, "", &["y.txt"]);
        p1.got = got_of(&[("y.txt", 'e')]);
        let mut p0 = set_part(&key, 0, 2, "", &["x.txt"]);
        p0.got = got_of(&[("x.txt", 'd')]);
        apply_record(&mut streams, &mut pending, incoming(5, p1), "server", 4);
        apply_record(&mut streams, &mut pending, incoming(4, p0), "server", 5);
        let want = got_of(&[("a.txt", 'c'), ("x.txt", 'd'), ("y.txt", 'e')]);
        assert_eq!(streams[&id].got, want);
        // Packing: each record lists the got of its files only.
        let tags = vec![ROOT_TAG.to_string()];
        let mut base = base_body("put");
        base.got = got_of(&[("f1.txt", '1'), ("other.txt", '2')]);
        let files = vec![put_entry(&key, "f1.txt", 1)];
        let sealed = pack_records(&key, DEV, 1, &tags, &base, files, "put").unwrap();
        let opened = open_all(&key, &sealed);
        assert_eq!(opened[0].got, got_of(&[("f1.txt", '1')]));
        // fit_got: at most GOT_MAX paths, halved until the body fits.
        let mut big = base_body("bundle");
        for i in 0..3000u32 {
            let h = hex(&crate::util::sha256(&i.to_be_bytes()));
            let path = format!("src/{}.txt", &h[..24]);
            big.got.insert(path, h[24..64].to_string());
        }
        let fitted = fit_got(&key, big).unwrap();
        assert!(!fitted.got.is_empty() && fitted.got.len() < GOT_MAX);
        let sealed = seal_record(&key, DEV, 1, &tags, &fitted).unwrap();
        assert!(sealed.body.len() <= BODY_MAX);
    }
}
