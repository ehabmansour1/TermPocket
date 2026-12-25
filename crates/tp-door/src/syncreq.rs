//! The pure half of the Upload/Get transport (port of `agent/src/syncNet.js:25-178, 446-532`):
//! the request allowlist, query and body checks of tp-services' `{"t":"net"}` requests, URL
//! helpers, the relay error mapping and one HTTPS request with its answer caps.
//!
//! Every text here is the engine's, byte for byte (m67 §4.6); tests compare fixed prefixes only
//! where the cause is an OS or library message.

use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::door::DoorError;

/// Deadline of one services request, counted from its arrival (queue time included).
pub(crate) const SYNC_NET_TIMEOUT_MS: u64 = 60_000;
/// Requests to the relay at the same time; the rest wait in a FIFO queue.
pub(crate) const SYNC_NET_MAX_INFLIGHT: usize = 4;
/// Requests waiting for a slot; more are answered "too many requests" at once.
pub(crate) const MAX_QUEUE: usize = 64;
const MAX_JSON_BODY: usize = 1_153_433; // Math.floor(1.1 * 1024 * 1024)
const MAX_BIN_BODY: usize = 1024 * 1024 + 64 * 1024;
/// A relay 1.3 pin set: at most 65,536 object ids of 64 hex characters, each followed by "\n".
const MAX_PINS_BODY: usize = 65_536 * 65;
const MAX_JSON_ANSWER: usize = 2 * 1024 * 1024;
const MAX_BIN_ANSWER: usize = 1536 * 1024;
const MAX_QUERY_VALUES: usize = 32;
const MAX_PATH: usize = 128;

pub(crate) const NO_SERVER: &str = "Upload needs your server: pair this computer with a code (Welcome › PCs), or set up your relay (docs/relay.md)";
pub(crate) const OLD_RELAY: &str =
    "your server does not have Upload/Get yet: update the relay to 1.2 (docs/relay.md)";
pub(crate) const REFUSED: &str =
    "your server refused this computer (HTTP 401): it was removed from Upload/Get";
pub(crate) const BUSY: &str = "your server is busy: try again in a moment";

/// The relay's own error codes (relay/server.js, relay/sync.js) passed on as they are; any other
/// `E_…` code becomes `E_RELAY` (a `DoorError` code is a static string).
const RELAY_CODES: [&str; 17] = [
    "E_AUTH",
    "E_BADREQ",
    "E_BUSY",
    "E_FORBIDDEN",
    "E_FULL",
    "E_INTERNAL",
    "E_LENGTH",
    "E_LIMIT",
    "E_METHOD",
    "E_MISSING",
    "E_NOREF",
    "E_NOTFOUND",
    "E_RATE",
    "E_STALE",
    "E_SYNC_OFF",
    "E_TOOBIG",
    "E_TOOMANY",
];

// ---- small text helpers ---------------------------------------------------------------------

/// The first `n` UTF-16 code units of `s` (JS `s.slice(0, n)`; a split pair is dropped).
pub(crate) fn cut_utf16(s: &str, n: usize) -> String {
    let mut used = 0usize;
    let mut out = String::new();
    for c in s.chars() {
        used += c.len_utf16();
        if used > n {
            break;
        }
        out.push(c);
    }
    out
}

/// JS `String.prototype.trim` whitespace (Unicode White_Space plus U+FEFF).
fn js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

/// devices.js `cleanDevice`: control characters removed, trimmed, at most 64 UTF-16 units.
pub(crate) fn clean_device(v: Option<&Value>) -> String {
    let Some(s) = v.and_then(Value::as_str) else {
        return String::new();
    };
    let kept: String = s
        .chars()
        .filter(|c| {
            let u = u32::from(*c);
            u > 0x1f && !(0x7f..=0x9f).contains(&u)
        })
        .collect();
    let cut = cut_utf16(kept.trim_matches(js_space), 64);
    cut.trim_matches(js_space).to_string()
}

fn is_lower_hex(b: u8) -> bool {
    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
}

/// `^[0-9a-f]{n}$`
fn lower_hex_len(s: &str, n: usize) -> bool {
    s.len() == n && s.bytes().all(is_lower_hex)
}

/// `^s_[0-9a-f]{24}$`
pub(crate) fn sync_id_ok(s: &str) -> bool {
    s.strip_prefix("s_")
        .is_some_and(|r| r.len() == 24 && r.bytes().all(is_lower_hex))
}

/// `^[A-Za-z0-9_-]{43}$`
pub(crate) fn sync_secret_ok(s: &str) -> bool {
    s.len() == 43
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `^[0-9a-f]{16}$` (the relay's data epoch; also a key id `kid`).
pub(crate) fn epoch_ok(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(is_lower_hex)
}

/// relayClient.js `MACHINE_RE`: `^[0-9A-Za-z_-]{8,64}$`.
pub(crate) fn machine_ok(s: &str) -> bool {
    (8..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// devices.js `DEVICE_ID_RE`: `^d_[0-9A-HJKMNP-TV-Z]{26}$` (Crockford base32).
pub(crate) fn device_id_ok(s: &str) -> bool {
    s.strip_prefix("d_").is_some_and(|r| {
        r.len() == 26
            && r.bytes().all(|b| {
                b.is_ascii_digit()
                    || (b.is_ascii_uppercase() && !matches!(b, b'I' | b'L' | b'O' | b'U'))
            })
    })
}

/// A string field of a JSON object, if it is one.
pub(crate) fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// `Number.isSafeInteger(v) && v > 0` (also for `5.0`).
pub(crate) fn safe_positive(v: Option<&Value>) -> Option<u64> {
    let n = v?;
    let max = 9_007_199_254_740_991u64;
    if let Some(u) = n.as_u64() {
        return (u > 0 && u <= max).then_some(u);
    }
    let f = n.as_f64()?;
    if f.is_finite() && f.fract() == 0.0 && f > 0.0 && f <= max as f64 {
        Some(f as u64)
    } else {
        None
    }
}

/// syncNet.js `finiteOrNull`: a finite number ≥ 0 as it was sent, else null.
pub(crate) fn finite_or_null(v: Option<&Value>) -> Value {
    match v {
        Some(Value::Number(n)) if n.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0) => {
            Value::Number(n.clone())
        }
        _ => Value::Null,
    }
}

/// Lowercase hex of `b`.
pub(crate) fn hex(b: &[u8]) -> String {
    const D: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push(char::from(D[usize::from(x >> 4)]));
        s.push(char::from(D[usize::from(x & 15)]));
    }
    s
}

// ---- limits ---------------------------------------------------------------------------------

/// Relay limits (relay 1.2 defaults until `/usage` answers).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    pub obj: u64,
    pub log: u64,
    pub have: u64,
    pub records: u64,
    pub objs: u64,
}

pub(crate) const DEFAULT_LIMITS: Limits = Limits {
    obj: 1_048_576,
    log: 65_536,
    have: 1024,
    records: 64,
    objs: 256,
};

impl Limits {
    /// syncNet.js `cleanLimits`: positive safe integers only, defaults for the rest.
    pub(crate) fn clean(v: Option<&Value>) -> Limits {
        let mut out = DEFAULT_LIMITS;
        let Some(o) = v.filter(|x| x.is_object()) else {
            return out;
        };
        if let Some(n) = safe_positive(o.get("obj")) {
            out.obj = n;
        }
        if let Some(n) = safe_positive(o.get("log")) {
            out.log = n;
        }
        if let Some(n) = safe_positive(o.get("have")) {
            out.have = n;
        }
        if let Some(n) = safe_positive(o.get("records")) {
            out.records = n;
        }
        if let Some(n) = safe_positive(o.get("objs")) {
            out.objs = n;
        }
        out
    }

    pub(crate) fn to_json(self) -> Value {
        json!({
            "obj": self.obj,
            "log": self.log,
            "have": self.have,
            "records": self.records,
            "objs": self.objs,
        })
    }
}

// ---- allowlist, query, body -----------------------------------------------------------------

/// May the services send `method path` to the relay? (exact paths only, syncNet.js:71-88).
pub(crate) fn allowed_net(method: &str, path: &str) -> bool {
    if path.len() > MAX_PATH {
        return false;
    }
    if let Some(id) = path.strip_prefix("/sync/v1/obj/") {
        if id == "have" {
            return method == "POST";
        }
        return (method == "PUT" || method == "GET") && lower_hex_len(id, 64);
    }
    // Relay 1.3: the vault (one ref by its 32-hex tag) and pin sets (by their 64-hex id).
    if let Some(tag) = path.strip_prefix("/sync/v1/vault/") {
        return matches!(method, "GET" | "PUT" | "DELETE") && lower_hex_len(tag, 32);
    }
    if let Some(id) = path.strip_prefix("/sync/v1/pins/") {
        return method == "PUT" && lower_hex_len(id, 64);
    }
    matches!(
        (method, path),
        ("GET", "/sync/v1/vault")
            | ("POST", "/sync/v1/log")
            | ("GET", "/sync/v1/log")
            | ("POST", "/sync/v1/ack")
            | ("GET", "/sync/v1/usage")
            | ("POST", "/sync/v1/reset")
            | ("GET", "/sync/v1/devices")
            | ("POST", "/sync/v1/devices/self")
    )
}

fn query_key_ok(k: &str) -> bool {
    (1..=16).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_lowercase())
}

fn query_value_ok(v: &str) -> bool {
    (1..=64).contains(&v.len())
        && v.bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase() || b == b'_' || b == b'-')
}

/// `?k=v&k=v2` from `{k: "v" | ["v", "v2"]}`; `""` for none; `None` when a key or value is not
/// allowed (syncNet.js:91-107). Keys and values need no escaping (`[a-z]`, `[0-9a-z_-]`).
pub(crate) fn sync_query(query: Option<&Value>) -> Option<String> {
    let q = match query {
        None | Some(Value::Null) => return Some(String::new()),
        Some(Value::Object(m)) => m,
        Some(_) => return None,
    };
    let mut parts: Vec<String> = Vec::new();
    for (k, v) in q {
        if !query_key_ok(k) {
            return None;
        }
        let values: Vec<&Value> = match v {
            Value::Array(a) => a.iter().collect(),
            other => vec![other],
        };
        for x in values {
            let s = x.as_str().filter(|s| query_value_ok(s))?;
            if parts.len() >= MAX_QUERY_VALUES {
                return None;
            }
            parts.push(format!("{k}={s}"));
        }
    }
    if parts.is_empty() {
        Some(String::new())
    } else {
        Some(format!("?{}", parts.join("&")))
    }
}

/// `^[A-Za-z0-9+/_-]*={0,2}$`
fn b64_text_ok(s: &str) -> bool {
    let body = s.trim_end_matches('=');
    s.len() - body.len() <= 2
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'_' | b'-'))
}

/// Node's `Buffer.from(text, "base64")` for text that passed `b64_text_ok`: both alphabets,
/// stops at the first `=`, incomplete trailing bits are dropped.
pub(crate) fn b64_decode_lenient(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3 + 3);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for b in s.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => break,
        };
        acc = ((acc << 6) | u32::from(v)) & 0xffff;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    out
}

/// A checked services request, ready to send.
#[derive(Debug, Clone)]
pub(crate) struct Prepared {
    pub method: String,
    pub path: String,
    pub search: String,
    pub body: Option<Vec<u8>>,
    pub content_type: Option<&'static str>,
}

fn refused(e: &str) -> Answer {
    Answer::fail(e)
}

/// The largest binary body for `path` (an allowed one): a pin set may be larger than an object.
fn bin_cap(path: &str) -> usize {
    if path.starts_with("/sync/v1/pins/") {
        MAX_PINS_BODY
    } else {
        MAX_BIN_BODY
    }
}

/// Validates a services request (syncNet.js:626-658): the prepared request, or the answer.
pub(crate) fn prepare(req: Option<&Value>) -> Result<Prepared, Answer> {
    let not_allowed = || refused("not allowed");
    let too_large = || refused("request too large");
    let Some(req) = req.filter(|r| r.is_object()) else {
        return Err(not_allowed());
    };
    let (Some(method), Some(path)) = (str_field(req, "method"), str_field(req, "path")) else {
        return Err(not_allowed());
    };
    if !allowed_net(method, path) {
        return Err(not_allowed());
    }
    let Some(search) = sync_query(req.get("query")) else {
        return Err(not_allowed());
    };
    let json_body = req.get("json");
    let b64_body = req.get("b64");
    if json_body.is_some() && b64_body.is_some() {
        return Err(not_allowed());
    }
    if method == "GET" && (json_body.is_some() || b64_body.is_some()) {
        return Err(not_allowed());
    }
    let mut body = None;
    let mut content_type = None;
    if let Some(j) = json_body {
        let Ok(text) = serde_json::to_string(j) else {
            return Err(not_allowed());
        };
        if text.len() > MAX_JSON_BODY {
            return Err(too_large());
        }
        body = Some(text.into_bytes());
        content_type = Some("application/json");
    } else if let Some(b) = b64_body {
        let Some(text) = b.as_str() else {
            return Err(not_allowed());
        };
        let cap = bin_cap(path);
        if text.len() > cap.div_ceil(3) * 4 + 4 {
            return Err(too_large());
        }
        if !b64_text_ok(text) {
            return Err(not_allowed());
        }
        let bytes = b64_decode_lenient(text);
        if bytes.len() > cap {
            return Err(too_large());
        }
        body = Some(bytes);
        content_type = Some("application/octet-stream");
    }
    Ok(Prepared {
        method: method.to_string(),
        path: path.to_string(),
        search,
        body,
        content_type,
    })
}

// ---- origins --------------------------------------------------------------------------------

/// syncNet.js `parseOrigin`: an http(s) URL without user info, path, query or fragment.
fn parse_origin(value: &str) -> Option<url::Url> {
    if value.trim_matches(js_space).is_empty() || value.encode_utf16().count() > 300 {
        return None;
    }
    let u = url::Url::parse(value.trim_matches(js_space)).ok()?;
    if u.scheme() != "https" && u.scheme() != "http" {
        return None;
    }
    let path_ok = u.path().is_empty() || u.path() == "/";
    let query_ok = u.query().is_none_or(str::is_empty);
    let hash_ok = u.fragment().is_none_or(str::is_empty);
    let host_ok = u.host_str().is_some_and(|h| !h.is_empty());
    if !u.username().is_empty() || u.password().is_some() || !path_ok || !query_ok || !hash_ok {
        return None;
    }
    host_ok.then_some(u)
}

/// The `scheme://host[:port]` of a parsed URL (WHATWG `URL.origin`).
fn origin_of(u: &url::Url) -> String {
    u.origin().ascii_serialization()
}

/// The origin of a `sync.json` `url` (any http(s) origin), or `None`.
pub(crate) fn stored_origin(value: &str) -> Option<String> {
    parse_origin(value).map(|u| origin_of(&u))
}

/// syncNet.js `syncBaseUrl`: `https://host[:port]`, or `http://127.0.0.1|localhost` (tests).
pub(crate) fn sync_base_url(value: &str) -> Option<String> {
    let u = parse_origin(value)?;
    let local = matches!(u.host_str(), Some("127.0.0.1") | Some("localhost"));
    if u.scheme() == "https" || (u.scheme() == "http" && local) {
        Some(origin_of(&u))
    } else {
        None
    }
}

/// syncNet.js `relayHttpOrigin`: `wss→https`, `ws→http`, path dropped; `None` otherwise.
pub(crate) fn relay_http_origin(url: &str) -> Option<String> {
    let t = url.trim_matches(js_space);
    let mapped = match t.get(..2) {
        Some(p) if p.eq_ignore_ascii_case("ws") => format!("http{}", t.get(2..).unwrap_or("")),
        _ => t.to_string(),
    };
    let u = url::Url::parse(&mapped).ok()?;
    if u.scheme() == "https" || u.scheme() == "http" {
        Some(origin_of(&u))
    } else {
        None
    }
}

/// A path for the debug log: object ids cut to 8 characters (syncNet.js:145-147).
pub(crate) fn short_path(p: &str) -> String {
    match p.strip_prefix("/sync/v1/obj/") {
        Some(id) if id.len() == 64 && id.bytes().all(is_lower_hex) => {
            format!("/sync/v1/obj/{}…", id.get(..8).unwrap_or(""))
        }
        _ => p.to_string(),
    }
}

// ---- answers and errors ---------------------------------------------------------------------

/// One relay answer (syncNet.js `http()`): `status` 0 = network error, timeout or oversized.
#[derive(Debug, Clone, Default)]
pub(crate) struct Answer {
    pub status: u16,
    pub json: Option<Value>,
    pub b64: Option<String>,
    pub e: Option<String>,
    pub code: Option<String>,
    /// A network failure (not a timeout, not an oversized answer).
    pub network: bool,
    /// The connection was reset or closed under the request (probeSize's "too-big").
    pub reset: bool,
}

impl Answer {
    pub(crate) fn fail(e: &str) -> Answer {
        Answer {
            e: Some(e.to_string()),
            ..Answer::default()
        }
    }

    pub(crate) fn nocred() -> Answer {
        Answer {
            e: Some("no sync credential".to_string()),
            code: Some("nocred".to_string()),
            ..Answer::default()
        }
    }

    /// The wire answer `{status, json?, b64?, e?, code?}` (internal fields dropped).
    pub(crate) fn wire(&self) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        m.insert("status".to_string(), Value::from(self.status));
        if let Some(j) = &self.json {
            m.insert("json".to_string(), j.clone());
        }
        if let Some(b) = &self.b64 {
            m.insert("b64".to_string(), Value::from(b.clone()));
        }
        if let Some(e) = &self.e {
            m.insert("e".to_string(), Value::from(e.clone()));
        }
        if let Some(c) = &self.code {
            m.insert("code".to_string(), Value::from(c.clone()));
        }
        m
    }

    fn json_code(&self) -> Option<&str> {
        self.json
            .as_ref()
            .and_then(|j| str_field(j, "code"))
            .filter(|c| relay_code_ok(c))
    }

    /// The relay answered with one of its JSON errors (`{code:"E_…"}`).
    pub(crate) fn is_relay_code(&self) -> bool {
        self.json_code().is_some()
    }

    /// A relay older than 1.2: 404/405 that is not a 1.2 JSON error.
    pub(crate) fn is_old_relay(&self) -> bool {
        (self.status == 404 || self.status == 405) && !self.is_relay_code()
    }

    /// 503 with `E_SYNC_OFF`: Upload/Get is turned off on the relay.
    pub(crate) fn is_sync_off(&self) -> bool {
        self.status == 503
            && self.json.as_ref().and_then(|j| str_field(j, "code")) == Some("E_SYNC_OFF")
    }

    /// The relay's `e` text, when it sent a non-empty one.
    pub(crate) fn json_e(&self) -> Option<&str> {
        self.json
            .as_ref()
            .and_then(|j| str_field(j, "e"))
            .filter(|e| !e.is_empty())
    }
}

/// `^E_[A-Z_]+$`
fn relay_code_ok(c: &str) -> bool {
    c.strip_prefix("E_")
        .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'))
}

/// A coded door error.
pub(crate) fn coded(code: &'static str, message: impl Into<String>) -> DoorError {
    DoorError {
        code: Some(code),
        message: message.into(),
        data: None,
    }
}

/// The coded error for a failed relay answer (syncNet.js `relayError`, :166-178).
pub(crate) fn relay_error(r: &Answer) -> DoorError {
    if r.status == 0 {
        if r.code.as_deref() == Some("nocred") {
            return coded("E_SYNC_NOSERVER", NO_SERVER);
        }
        let e =
            r.e.as_deref()
                .filter(|e| !e.is_empty())
                .unwrap_or("no answer");
        return coded(
            "E_SYNC_OFFLINE",
            format!("your server cannot be reached: {e}"),
        );
    }
    if r.status == 401 {
        return coded("E_SYNC_OFFLINE", REFUSED);
    }
    if r.is_old_relay() {
        return coded("E_SYNC_NOSERVER", OLD_RELAY);
    }
    if r.is_sync_off() {
        let e = r
            .json_e()
            .unwrap_or("Upload/Get is turned off on your server");
        return coded("E_SYNC_NOSERVER", e);
    }
    if r.status == 429 || r.status == 503 {
        return coded("E_SYNC_OFFLINE", BUSY);
    }
    if r.status == 507 {
        return coded("E_SYNC_FULL", "your server's sync space is full");
    }
    let e = match (r.json_e(), r.e.as_deref()) {
        (Some(e), _) => cut_utf16(e, 300),
        (None, Some(e)) if !e.is_empty() => e.to_string(),
        _ => format!("HTTP {}", r.status),
    };
    let code = r
        .json_code()
        .and_then(|c| RELAY_CODES.iter().copied().find(|k| *k == c))
        .unwrap_or("E_RELAY");
    coded(code, e)
}

// ---- one HTTP request -----------------------------------------------------------------------

/// One request to the relay (syncNet.js `http()`).
pub(crate) struct HttpReq<'a> {
    pub method: &'a str,
    /// `scheme://host[:port]` of the server.
    pub origin: &'a str,
    pub path: &'a str,
    pub search: &'a str,
    pub body: Option<Vec<u8>>,
    pub content_type: Option<&'static str>,
    pub auth: &'a str,
    pub timeout: Duration,
}

/// Texts of a connection that was reset or closed under the request (Node: ECONNRESET, EPIPE,
/// "other side closed", "socket hang up").
const RESET_WORDS: [&str; 6] = [
    "connection reset",
    "broken pipe",
    "connection closed",
    "incomplete message",
    "unexpected eof",
    "unexpected end of file",
];

/// The innermost message of an error chain (Node: `err.cause?.message || err.message`), and
/// whether the connection was reset or closed under the request.
fn describe(err: &reqwest::Error) -> (String, bool) {
    let mut msg = err.to_string();
    let mut reset = false;
    let mut cur: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    while let Some(e) = cur {
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind as K;
            if matches!(
                io.kind(),
                K::ConnectionReset | K::ConnectionAborted | K::BrokenPipe | K::UnexpectedEof
            ) {
                reset = true;
            }
        }
        msg = e.to_string();
        cur = e.source();
    }
    let lower = msg.to_ascii_lowercase();
    if RESET_WORDS.iter().any(|k| lower.contains(k)) {
        reset = true;
    }
    if msg.is_empty() {
        msg = "network error".to_string();
    }
    (cut_utf16(&msg, 300), reset)
}

fn network_failure(err: &reqwest::Error) -> Answer {
    if err.is_timeout() {
        return Answer::fail("timeout");
    }
    let (e, reset) = describe(err);
    Answer {
        e: Some(e),
        network: true,
        reset,
        ..Answer::default()
    }
}

const TOO_LARGE: &str = "the relay's answer is too large";

/// The request itself, without the deadline and the stop signal.
async fn exchange(client: &reqwest::Client, req: HttpReq<'_>) -> Answer {
    let Ok(method) = reqwest::Method::from_bytes(req.method.as_bytes()) else {
        return Answer::fail("not allowed");
    };
    let url = format!("{}{}{}", req.origin, req.path, req.search);
    let mut b = client
        .request(method, url)
        .header("Accept", "application/json, application/octet-stream")
        .header("Authorization", req.auth)
        .header("Cache-Control", "no-store");
    if let Some(body) = req.body {
        b = b
            .header(
                "Content-Type",
                req.content_type.unwrap_or("application/json"),
            )
            .body(body);
    }
    let mut res = match b.send().await {
        Ok(r) => r,
        Err(e) => return network_failure(&e),
    };
    let status = res.status().as_u16();
    // fetch(…, {redirect: "error"}) fails on a redirect: the same network error here.
    if res.status().is_redirection() {
        return Answer {
            e: Some("unexpected redirect".to_string()),
            network: true,
            ..Answer::default()
        };
    }
    let header = |name: &str| {
        res.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let ct = header("content-type")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let bin = ct.starts_with("application/octet-stream");
    let is_json = ct.starts_with("application/json");
    let cap = if bin { MAX_BIN_ANSWER } else { MAX_JSON_ANSWER };
    let declared = header("content-length").and_then(|v| v.trim().parse::<u64>().ok());
    if declared.is_some_and(|n| n > cap as u64) {
        return Answer::fail(TOO_LARGE);
    }
    let mut buf: Vec<u8> = Vec::new();
    loop {
        match res.chunk().await {
            Ok(Some(chunk)) => {
                if buf.len() + chunk.len() > cap {
                    return Answer::fail(TOO_LARGE);
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => return network_failure(&e),
        }
    }
    let mut out = Answer {
        status,
        ..Answer::default()
    };
    if bin {
        out.b64 = Some(STANDARD.encode(&buf));
    } else if is_json {
        match serde_json::from_slice::<Value>(&buf) {
            Ok(v) => out.json = Some(v),
            Err(_) => out.e = Some("bad JSON from the relay".to_string()),
        }
    } else if !buf.is_empty() {
        out.e = Some(format!("unexpected answer from the relay (HTTP {status})"));
    }
    out
}

/// One HTTP request to the relay. Never fails: status 0 for a network error (`network`), a
/// timeout (`e:"timeout"`), an answer that is too large, or the door stopping.
pub(crate) async fn send(
    client: Option<&reqwest::Client>,
    req: HttpReq<'_>,
    mut stop: watch::Receiver<bool>,
) -> Answer {
    let Some(client) = client else {
        return Answer {
            e: Some("no HTTPS client".to_string()),
            network: true,
            ..Answer::default()
        };
    };
    if req.timeout.is_zero() {
        return Answer::fail("timeout");
    }
    if *stop.borrow() {
        return Answer::fail("engine shutting down");
    }
    let limit = req.timeout;
    tokio::select! {
        r = tokio::time::timeout(limit, exchange(client, req)) => match r {
            Ok(a) => a,
            Err(_) => Answer::fail("timeout"),
        },
        _ = stop.wait_for(|v| *v) => Answer::fail("engine shutting down"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VECTORS: &str = include_str!("../../../agent/test/vectors/syncnet.json");

    fn cases(kind: &str) -> Vec<Value> {
        let v: Value = serde_json::from_str(VECTORS).unwrap_or(Value::Null);
        v["cases"]
            .as_array()
            .map(|a| a.iter().filter(|c| c["kind"] == kind).cloned().collect())
            .unwrap_or_default()
    }

    #[test]
    fn allowlist_vectors() {
        let all = cases("allow");
        assert!(!all.is_empty());
        for c in all {
            let m = c["method"].as_str().unwrap_or("");
            let p = c["path"].as_str().unwrap_or("");
            assert_eq!(allowed_net(m, p), c["ok"] == true, "{m} {p}");
        }
    }

    #[test]
    fn query_vectors() {
        let all = cases("query");
        assert!(!all.is_empty());
        for c in all {
            let q = c.get("query");
            let got = sync_query(q.filter(|v| !v.is_null()));
            match c["out"].as_str() {
                Some(s) => assert_eq!(got.as_deref(), Some(s), "{c}"),
                None => assert!(got.is_none(), "{c}"),
            }
        }
    }

    #[test]
    fn body_vectors() {
        let all = cases("body");
        assert!(!all.is_empty());
        for c in all {
            let mut req = c["req"].clone();
            // Generated bodies: {"b64Bytes": n} → n zero bytes in base64, {"jsonBytes": n} → a string.
            if let Some(n) = c["b64Bytes"].as_u64() {
                req["b64"] = Value::from(STANDARD.encode(vec![0u8; n as usize]));
            }
            if let Some(n) = c["jsonChars"].as_u64() {
                req["json"] = Value::from("x".repeat(n as usize));
            }
            let got = prepare(Some(&req));
            match c["e"].as_str() {
                Some(e) => assert_eq!(got.err().and_then(|a| a.e).as_deref(), Some(e), "{c}"),
                None => assert!(got.is_ok(), "{c}"),
            }
        }
    }

    #[test]
    fn lenient_base64_matches_node() {
        assert_eq!(b64_decode_lenient("aGVsbG8="), b"hello");
        assert_eq!(b64_decode_lenient("aGVsbG8"), b"hello");
        assert_eq!(b64_decode_lenient("-_-_"), vec![0xfb, 0xff, 0xbf]);
        assert_eq!(b64_decode_lenient("+/+/"), vec![0xfb, 0xff, 0xbf]);
        assert_eq!(b64_decode_lenient(""), Vec::<u8>::new());
        assert!(b64_text_ok("ab+/_-=="));
        assert!(!b64_text_ok("ab==="));
        assert!(!b64_text_ok("a b"));
    }

    #[test]
    fn origins() {
        assert_eq!(
            sync_base_url("https://pc.example.com/").as_deref(),
            Some("https://pc.example.com")
        );
        assert_eq!(
            sync_base_url("https://PC.example.com:443").as_deref(),
            Some("https://pc.example.com")
        );
        assert_eq!(
            sync_base_url("http://127.0.0.1:9000").as_deref(),
            Some("http://127.0.0.1:9000")
        );
        assert_eq!(sync_base_url("http://pc.example.com"), None);
        assert_eq!(sync_base_url("https://u@pc.example.com"), None);
        assert_eq!(sync_base_url("https://pc.example.com/x"), None);
        assert_eq!(sync_base_url("https://pc.example.com/?a=1"), None);
        assert_eq!(sync_base_url("wss://pc.example.com"), None);
        assert_eq!(
            relay_http_origin(" WSS://pc.example.com:8443/agent ").as_deref(),
            Some("https://pc.example.com:8443")
        );
        assert_eq!(
            relay_http_origin("ws://127.0.0.1:5000").as_deref(),
            Some("http://127.0.0.1:5000")
        );
        assert_eq!(relay_http_origin("ftp://x"), None);
    }

    #[test]
    fn patterns() {
        assert!(sync_id_ok("s_0123456789abcdef01234567"));
        assert!(!sync_id_ok("s_0123456789ABCDEF01234567"));
        assert!(sync_secret_ok(&"A".repeat(43)));
        assert!(!sync_secret_ok(&"A".repeat(42)));
        assert!(epoch_ok("0123456789abcdef"));
        assert!(machine_ok("01CONFORMANCE000000000000A"));
        assert!(!machine_ok("short"));
        assert!(device_id_ok("d_01ARZ3NDEKTSV4RRFFQ69G5FAV"));
        assert!(!device_id_ok("d_01ARZ3NDEKTSV4RRFFQ69G5FAI"));
        assert_eq!(
            short_path(&format!("/sync/v1/obj/{}", "a".repeat(64))),
            "/sync/v1/obj/aaaaaaaa…"
        );
    }

    #[test]
    fn clean_device_like_node() {
        assert_eq!(clean_device(Some(&json!("  Laptop\u{7}  "))), "Laptop");
        assert_eq!(clean_device(Some(&json!(5))), "");
        assert_eq!(clean_device(Some(&json!("x".repeat(80)))).len(), 64);
        // 63 ASCII + an astral character (2 UTF-16 units) → the pair does not fit.
        let s = format!("{}\u{1F600}", "a".repeat(63));
        assert_eq!(clean_device(Some(&json!(s))), "a".repeat(63));
    }

    #[test]
    fn limits_are_clamped() {
        let v = json!({"obj": 5, "log": 0, "have": -1, "records": 2.0, "objs": "x"});
        let l = Limits::clean(Some(&v));
        assert_eq!(l.obj, 5);
        assert_eq!(l.log, DEFAULT_LIMITS.log);
        assert_eq!(l.have, DEFAULT_LIMITS.have);
        assert_eq!(l.records, 2);
        assert_eq!(l.objs, DEFAULT_LIMITS.objs);
    }

    #[test]
    fn relay_errors() {
        let a = |status: u16, json: Value| Answer {
            status,
            json: Some(json),
            ..Answer::default()
        };
        let e = relay_error(&Answer::nocred());
        assert_eq!(
            (e.code, e.message.as_str()),
            (Some("E_SYNC_NOSERVER"), NO_SERVER)
        );
        let e = relay_error(&Answer::fail("timeout"));
        assert_eq!(e.message, "your server cannot be reached: timeout");
        assert_eq!(relay_error(&a(401, json!({}))).message, REFUSED);
        assert_eq!(
            relay_error(&a(404, json!({}))).code,
            Some("E_SYNC_NOSERVER")
        );
        let e = relay_error(&a(404, json!({"code": "E_NOTFOUND", "e": "gone"})));
        assert_eq!((e.code, e.message.as_str()), (Some("E_NOTFOUND"), "gone"));
        let e = relay_error(&a(503, json!({"code": "E_SYNC_OFF", "e": "off here"})));
        assert_eq!(
            (e.code, e.message.as_str()),
            (Some("E_SYNC_NOSERVER"), "off here")
        );
        assert_eq!(relay_error(&a(429, json!({}))).message, BUSY);
        assert_eq!(relay_error(&a(507, json!({}))).code, Some("E_SYNC_FULL"));
        // Relay 1.3: a missing vault ref and too many refs pass as they are.
        let e = relay_error(&a(404, json!({"code": "E_NOREF", "e": "none"})));
        assert_eq!((e.code, e.message.as_str()), (Some("E_NOREF"), "none"));
        let e = relay_error(&a(409, json!({"code": "E_TOOMANY", "e": "too many"})));
        assert_eq!(e.code, Some("E_TOOMANY"));
        let e = relay_error(&a(400, json!({"code": "E_WHATEVER"})));
        assert_eq!((e.code, e.message.as_str()), (Some("E_RELAY"), "HTTP 400"));
    }

    #[test]
    fn vault_routes() {
        let tag = "0123456789abcdef0123456789abcdef";
        let upper = tag.to_uppercase();
        let id = "a".repeat(64);
        assert!(allowed_net("GET", "/sync/v1/vault"));
        for m in ["GET", "PUT", "DELETE"] {
            assert!(allowed_net(m, &format!("/sync/v1/vault/{tag}")), "{m}");
        }
        assert!(allowed_net("PUT", &format!("/sync/v1/pins/{id}")));
        let never = [
            ("PUT", "/sync/v1/vault".to_string()),
            ("POST", format!("/sync/v1/vault/{tag}")),
            ("GET", format!("/sync/v1/vault/{upper}")),
            ("GET", format!("/sync/v1/vault/{tag}0")),
            ("GET", format!("/sync/v1/vault/{tag}/x")),
            ("GET", "/sync/v1/vault/".to_string()),
            ("GET", format!("/sync/v1/pins/{id}")),
            ("DELETE", format!("/sync/v1/pins/{id}")),
            ("PUT", format!("/sync/v1/pins/{tag}")),
            ("PUT", "/sync/v1/pins".to_string()),
        ];
        for (m, p) in never {
            assert!(!allowed_net(m, &p), "{m} {p}");
        }
    }

    #[test]
    fn vault_bodies() {
        let path = "/sync/v1/vault/0123456789abcdef0123456789abcdef";
        let put = json!({"method": "PUT", "path": path, "json": {"expect": 0, "body": "AAAA"}});
        let p = prepare(Some(&put)).ok();
        assert_eq!(p.and_then(|r| r.content_type), Some("application/json"));
        // DELETE /vault/<tag> carries {expect}.
        let del = json!({"method": "DELETE", "path": path, "json": {"expect": 7}});
        let p = prepare(Some(&del)).ok();
        assert_eq!(p.and_then(|r| r.body), Some(br#"{"expect":7}"#.to_vec()));
        let get = json!({"method": "GET", "path": path, "query": {"ver": "12"}});
        let p = prepare(Some(&get)).ok();
        assert_eq!(p.map(|r| r.search).as_deref(), Some("?ver=12"));
        let get = json!({"method": "GET", "path": path, "json": {"expect": 7}});
        assert!(prepare(Some(&get)).is_err());
    }

    /// A PUT of `n` zero bytes (base64).
    fn bin_put(path: &str, n: usize) -> Value {
        json!({"method": "PUT", "path": path, "b64": STANDARD.encode(vec![0u8; n])})
    }

    #[test]
    fn pin_sets_may_be_larger_than_objects() {
        let pins = format!("/sync/v1/pins/{}", "b".repeat(64));
        let obj = format!("/sync/v1/obj/{}", "b".repeat(64));
        assert_eq!(MAX_PINS_BODY, 4_259_840);
        assert!(prepare(Some(&bin_put(&pins, MAX_PINS_BODY))).is_ok());
        let e = prepare(Some(&bin_put(&pins, MAX_PINS_BODY + 1))).err();
        assert_eq!(e.and_then(|a| a.e).as_deref(), Some("request too large"));
        assert!(prepare(Some(&bin_put(&obj, MAX_BIN_BODY))).is_ok());
        let e = prepare(Some(&bin_put(&obj, MAX_BIN_BODY + 1))).err();
        assert_eq!(e.and_then(|a| a.e).as_deref(), Some("request too large"));
    }

    #[test]
    fn wire_drops_internal_fields() {
        let mut a = Answer::fail("x");
        a.network = true;
        a.reset = true;
        let w = Value::Object(a.wire());
        assert_eq!(w, json!({"status": 0, "e": "x"}));
    }
}
