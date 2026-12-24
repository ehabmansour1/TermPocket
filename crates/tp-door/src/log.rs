//! The door's logger (m67 D22): the engine's line format `YYYY-MM-DD HH:MM:SS LEVEL[ [scope]] text`
//! (local time, 5-character level field), redaction of every line (monitor.js:40-76), and the
//! 200-entry ring of `{at, level, scope, msg}` that `/status` shows. Every non-DEBUG entry also
//! goes to the entry tap (M6: the `{"t":"log"}` lines the door sends to Node).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

use regex::{Captures, Regex};
use serde_json::{json, Value};

use crate::util::{is_js_space, js_len, js_slice, lock, now_ms};

/// Where formatted lines go (the host's engine.log writer, or stderr in the bin).
pub(crate) type Sink = tp_services::LogFn;
/// Receives every non-DEBUG ring entry (already redacted).
pub(crate) type EntryTap = Arc<dyn Fn(&Value) + Send + Sync>;

const REDACTED: &str = "[redacted]";
/// The ring keeps this many entries.
const RING_MAX: usize = 200;
/// A ring message is cut to this many UTF-16 units (plus "…").
const MSG_MAX: usize = 2000;
/// Literal secrets shorter than this are not registered (monitor.js `secret.length >= 8`).
const SECRET_MIN: usize = 8;

/// A scoped logger; clones share the sink, the secrets and the ring.
#[derive(Clone)]
pub(crate) struct Log {
    shared: Arc<Shared>,
    scope: String,
}

struct Shared {
    sink: Sink,
    debug: bool,
    secrets: Mutex<Vec<String>>,
    ring: Mutex<VecDeque<Value>>,
    tap: Mutex<Option<EntryTap>>,
}

impl Log {
    /// A root logger; DEBUG lines only when `TERMPOCKET_DEBUG` is `1`, `true` or `yes`.
    pub(crate) fn new(sink: Sink) -> Log {
        let debug = std::env::var("TERMPOCKET_DEBUG").is_ok_and(|v| debug_flag(&v));
        Log::with_debug(sink, debug)
    }

    pub(crate) fn with_debug(sink: Sink, debug: bool) -> Log {
        let shared = Shared {
            sink,
            debug,
            secrets: Mutex::new(Vec::new()),
            ring: Mutex::new(VecDeque::new()),
            tap: Mutex::new(None),
        };
        Log {
            shared: Arc::new(shared),
            scope: String::new(),
        }
    }

    /// A logger that writes to stderr (relay clients started without a door, tests).
    #[allow(dead_code)] // RelayClient::start
    pub(crate) fn stderr() -> Log {
        let sink: Sink = Arc::new(|line: &str| {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "{line}");
        });
        Log::new(sink)
    }

    /// The unscoped logger sharing this one's sink, secrets and ring.
    pub(crate) fn root(&self) -> Log {
        Log {
            shared: Arc::clone(&self.shared),
            scope: String::new(),
        }
    }

    /// The child logger `scope:s` (or `s` at the root), like the engine's `log.child(s)`.
    pub(crate) fn scope(&self, s: &str) -> Log {
        let scope = if self.scope.is_empty() {
            s.to_string()
        } else {
            format!("{}:{s}", self.scope)
        };
        Log {
            shared: Arc::clone(&self.shared),
            scope,
        }
    }

    pub(crate) fn info(&self, m: &str) {
        self.write("INFO ", m);
    }

    pub(crate) fn warn(&self, m: &str) {
        self.write("WARN ", m);
    }

    pub(crate) fn error(&self, m: &str) {
        self.write("ERROR", m);
    }

    pub(crate) fn debug(&self, m: &str) {
        if self.shared.debug {
            self.write("DEBUG", m);
        }
    }

    /// A literal that must never be shown (≥ 8 characters): the relay key, the pipe secret, sync
    /// secrets, tokens.
    pub(crate) fn add_secret(&self, s: &str) {
        if js_len(s) < SECRET_MIN {
            return;
        }
        let mut secrets = lock(&self.shared.secrets);
        if !secrets.iter().any(|known| known == s) {
            secrets.push(s.to_string());
        }
    }

    /// Every registered literal replaced by `[redacted]` (for serialised JSON such as `/status`).
    pub(crate) fn redact_literals(&self, text: &str) -> String {
        let secrets = lock(&self.shared.secrets).clone();
        replace_literals(text, &secrets)
    }

    /// Literals, then the patterns (log lines and ring entries).
    pub(crate) fn redact(&self, text: &str) -> String {
        redact_patterns(&self.redact_literals(text))
    }

    /// The ring, oldest first.
    pub(crate) fn ring(&self) -> Vec<Value> {
        lock(&self.shared.ring).iter().cloned().collect()
    }

    /// Where every non-DEBUG entry goes as well (M6: `{"t":"log"}` lines to Node).
    pub(crate) fn set_tap(&self, tap: Option<EntryTap>) {
        *lock(&self.shared.tap) = tap;
    }

    fn write(&self, level: &str, text: &str) {
        let prefix = if self.scope.is_empty() {
            String::new()
        } else {
            format!(" [{}]", self.scope)
        };
        let line = self.redact(&format!("{} {level}{prefix} {text}", stamp()));
        (self.shared.sink)(&line);
        if level == "DEBUG" {
            return;
        }
        let entry = self.entry(level, text);
        {
            let mut ring = lock(&self.shared.ring);
            ring.push_back(entry.clone());
            while ring.len() > RING_MAX {
                ring.pop_front();
            }
        }
        let tap = lock(&self.shared.tap).clone();
        if let Some(tap) = tap {
            tap(&entry);
        }
    }

    /// `{at, level, scope, msg}` as the engine's ring builds it (monitor.js `push`).
    fn entry(&self, level: &str, text: &str) -> Value {
        let (scope, msg) = split_scope(&self.scope, text);
        let msg = if js_len(msg) > MSG_MAX {
            format!("{}…", js_slice(msg, MSG_MAX))
        } else {
            msg.to_string()
        };
        let level = level.trim().to_uppercase();
        json!({"at": now_ms(), "level": level, "scope": scope, "msg": self.redact(&msg)})
    }
}

/// `/^(1|true|yes)$/i`.
fn debug_flag(v: &str) -> bool {
    matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes")
}

/// An unscoped line that starts with `[name] ` names its own scope; otherwise `agent`.
fn split_scope<'a>(scope: &str, text: &'a str) -> (String, &'a str) {
    if !scope.is_empty() {
        return (scope.to_string(), text);
    }
    let Some(rest) = text.strip_prefix('[') else {
        return ("agent".to_string(), text);
    };
    let name_ok = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '.' | '-');
    let len = rest.find(|c: char| !name_ok(c)).unwrap_or(rest.len());
    let (name, tail) = rest.split_at(len);
    let Some(tail) = tail.strip_prefix(']') else {
        return ("agent".to_string(), text);
    };
    if name.is_empty() || name.len() > 40 {
        return ("agent".to_string(), text);
    }
    (name.to_string(), tail.trim_start_matches(is_js_space))
}

fn replace_literals(text: &str, secrets: &[String]) -> String {
    let mut s = text.to_string();
    for secret in secrets {
        if js_len(secret) >= SECRET_MIN && s.contains(secret.as_str()) {
            s = s.replace(secret.as_str(), REDACTED);
        }
    }
    s
}

// ---- patterns (monitor.js SECRET_PATTERNS, in order) ----

/// JavaScript's `\s` as a regex class body.
const WS: &str = concat!(
    r"\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}",
    r"\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}"
);

struct Patterns {
    token_link: Regex,
    pair_link: Regex,
    device_token: Regex,
    query: Regex,
    bearer: Regex,
    field: Regex,
    sync_cred: Regex,
    code_label: Regex,
    codes: Vec<Regex>,
}

fn patterns() -> Option<&'static Patterns> {
    static PATTERNS: OnceLock<Option<Patterns>> = OnceLock::new();
    PATTERNS.get_or_init(build_patterns).as_ref()
}

fn build_patterns() -> Option<Patterns> {
    let re = |p: String| Regex::new(&p).ok();
    let value = format!(r#"[^{WS}&"'<>\\]+"#);
    let codes = [
        r"^(?:[0-9A-Za-z]{5}-[0-9A-Za-z]{5}(?:-[0-9A-Za-z]{4}){7})",
        r"^(?:[0-9A-Za-z]{4}(?:-[0-9A-Za-z]{4}){6})",
        r"^(?:[0-9A-Za-z]{38})",
        r"^(?:[0-9A-Za-z]{28})",
    ];
    let mut compiled = Vec::new();
    for c in codes {
        compiled.push(re(c.to_string())?);
    }
    Some(Patterns {
        token_link: re(format!(r"((?i-u:#token=)){value}"))?,
        pair_link: re(format!(r#"((?i-u:[#&]pair=))[^&{WS}"'<>\\]+"#))?,
        device_token: re(r"d_[0-9A-HJKMNP-TV-Z]{26}\.[A-Za-z0-9_-]{43}".to_string())?,
        query: re(format!(r"((?i-u:[?&](?:token|key|access_token)=)){value}"))?,
        bearer: re(format!(r"((?i-u:bearer)[{WS}]+)[A-Za-z0-9._~+/=-]+"))?,
        field: re(format!(
            r#"("(?i-u:token|key|relayKey|proof|secret)"[{WS}]*:[{WS}]*")[^"]*(")"#
        ))?,
        sync_cred: re(r"s_[0-9a-f]{24}\.[A-Za-z0-9_-]{43}".to_string())?,
        code_label: re(r"(?i-u:sync code|#sk=)".to_string())?,
        codes: compiled,
    })
}

fn id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn prev_char(text: &str, at: usize) -> Option<char> {
    text[..at].chars().next_back()
}

fn next_char(text: &str, at: usize) -> Option<char> {
    text[at..].chars().next()
}

/// `re` with emulated lookarounds: a match counts only when `ok(before, after)` holds; otherwise
/// the search goes on one character later (as a JavaScript global replace does).
fn replace_checked(
    text: &str,
    re: &Regex,
    ok: &dyn Fn(Option<char>, Option<char>) -> bool,
    rep: &dyn Fn(&Captures) -> String,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut pos = 0;
    while pos <= text.len() {
        let Some(caps) = re.captures_at(text, pos) else {
            break;
        };
        let Some(m) = caps.get(0) else {
            break;
        };
        if ok(prev_char(text, m.start()), next_char(text, m.end())) {
            out.push_str(&text[last..m.start()]);
            out.push_str(&rep(&caps));
            last = m.end();
            pos = if m.end() > m.start() {
                m.end()
            } else {
                m.end() + next_char(text, m.end()).map_or(1, char::len_utf8)
            };
        } else {
            pos = m.start() + next_char(text, m.start()).map_or(1, char::len_utf8);
        }
    }
    out.push_str(&text[last.min(text.len())..]);
    out
}

fn group(caps: &Captures, i: usize) -> String {
    caps.get(i)
        .map(|m| m.as_str().to_string())
        .unwrap_or_default()
}

/// The sync code rule: `(\bsync code|#sk=)` + up to 3 of `[\s:="'`]` + one of the four code forms
/// (tried in order) not followed by `[0-9A-Za-z]`.
fn replace_codes(text: &str, p: &Patterns) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut pos = 0;
    while pos < text.len() {
        let Some(m) = p.code_label.find_at(text, pos) else {
            break;
        };
        let after_label = m.end();
        let hash = m.as_str().starts_with('#');
        let bounded = hash || !prev_char(text, m.start()).is_some_and(word_char);
        let mut hit = None;
        if bounded {
            let mut seps_end = after_label;
            for (n, (i, c)) in text[after_label..].char_indices().enumerate() {
                let sep = is_js_space(c) || matches!(c, ':' | '=' | '"' | '\'' | '`');
                if n >= 3 || !sep {
                    break;
                }
                seps_end = after_label + i + c.len_utf8();
            }
            let tail = &text[seps_end..];
            for code in &p.codes {
                if let Some(c) = code.find(tail) {
                    let end = seps_end + c.end();
                    if !next_char(text, end).is_some_and(|ch| ch.is_ascii_alphanumeric()) {
                        hit = Some((seps_end, end));
                        break;
                    }
                }
            }
        }
        match hit {
            Some((keep, end)) => {
                out.push_str(&text[last..keep]);
                out.push_str(REDACTED);
                last = end;
                pos = end;
            }
            None => pos = m.start() + next_char(text, m.start()).map_or(1, char::len_utf8),
        }
    }
    out.push_str(&text[last.min(text.len())..]);
    out
}

/// The pattern half of `redactSecrets` (monitor.js:40-76).
pub(crate) fn redact_patterns(text: &str) -> String {
    let Some(p) = patterns() else {
        return text.to_string();
    };
    let keep1 = |c: &Captures| format!("{}{REDACTED}", group(c, 1));
    let bounded =
        |b: Option<char>, a: Option<char>| !b.is_some_and(id_char) && !a.is_some_and(id_char);
    let whole = |_: &Captures| REDACTED.to_string();
    let mut s = p
        .token_link
        .replace_all(text, "${1}[redacted]")
        .into_owned();
    s = p.pair_link.replace_all(&s, "${1}[redacted]").into_owned();
    s = replace_checked(&s, &p.device_token, &bounded, &whole);
    s = p.query.replace_all(&s, "${1}[redacted]").into_owned();
    let word_start = |b: Option<char>, _: Option<char>| !b.is_some_and(word_char);
    s = replace_checked(&s, &p.bearer, &word_start, &keep1);
    s = p.field.replace_all(&s, "${1}[redacted]${2}").into_owned();
    s = replace_checked(&s, &p.sync_cred, &bounded, &whole);
    replace_codes(&s, p)
}

/// Local time as `YYYY-MM-DD HH:MM:SS`.
fn stamp() -> String {
    match os::local_time(now_ms()) {
        Some((y, mo, d, h, mi, s)) => format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}"),
        None => "0000-00-00 00:00:00".to_string(),
    }
}

/// A time as local `HH:MM` (the pairing page's "valid until"; pairing.js `hhmm`).
pub(crate) fn local_hhmm(ms: u64) -> String {
    match os::local_time(ms) {
        Some((_, _, _, h, mi, _)) => format!("{h:02}:{mi:02}"),
        None => "--:--".to_string(),
    }
}

#[cfg(windows)]
mod os {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

    pub(super) fn local_time(ms: u64) -> Option<(u32, u32, u32, u32, u32, u32)> {
        let ticks = ms.checked_add(11_644_473_600_000)?.checked_mul(10_000)?;
        let ft = FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        let mut utc = SYSTEMTIME::default();
        let mut local = SYSTEMTIME::default();
        // SAFETY: plain Win32 conversions between our own structs.
        unsafe {
            FileTimeToSystemTime(&ft, &mut utc).ok()?;
            SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).ok()?;
        }
        Some((
            u32::from(local.wYear),
            u32::from(local.wMonth),
            u32::from(local.wDay),
            u32::from(local.wHour),
            u32::from(local.wMinute),
            u32::from(local.wSecond),
        ))
    }
}

#[cfg(unix)]
mod os {
    pub(super) fn local_time(ms: u64) -> Option<(u32, u32, u32, u32, u32, u32)> {
        let t = libc::time_t::try_from(ms / 1000).ok()?;
        // SAFETY: tm is plain data; all-zero is a valid value.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        // SAFETY: localtime_r writes into our own `tm`.
        let r = unsafe { libc::localtime_r(&t, &mut tm) };
        if r.is_null() {
            return None;
        }
        let field = |v: libc::c_int| u32::try_from(v).ok();
        Some((
            field(tm.tm_year + 1900)?,
            field(tm.tm_mon + 1)?,
            field(tm.tm_mday)?,
            field(tm.tm_hour)?,
            field(tm.tm_min)?,
            field(tm.tm_sec)?,
        ))
    }
}

#[cfg(not(any(windows, unix)))]
mod os {
    pub(super) fn local_time(_ms: u64) -> Option<(u32, u32, u32, u32, u32, u32)> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture() -> (Log, Arc<Mutex<Vec<String>>>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&lines);
        let sink: Sink = Arc::new(move |l: &str| seen.lock().unwrap().push(l.to_string()));
        (Log::with_debug(sink, false), lines)
    }

    #[test]
    fn line_format_levels_and_scopes() {
        let (log, lines) = capture();
        log.info("plain");
        log.scope("relay").warn("connected");
        log.scope("relay").scope("data").error("x");
        log.debug("hidden");
        let lines = lines.lock().unwrap().clone();
        assert_eq!(lines.len(), 3);
        let stamp = &lines[0][..19];
        let b = stamp.as_bytes();
        assert!(b[4] == b'-' && b[7] == b'-' && b[10] == b' ' && b[13] == b':' && b[16] == b':');
        assert!(stamp.starts_with("20"), "{stamp}");
        assert_eq!(&lines[0][19..], " INFO  plain");
        assert_eq!(&lines[1][19..], " WARN  [relay] connected");
        assert_eq!(&lines[2][19..], " ERROR [relay:data] x");
        let ring = log.ring();
        assert_eq!(ring.len(), 3);
        assert_eq!(ring[0]["scope"], "agent");
        assert_eq!(ring[0]["level"], "INFO");
        assert_eq!(ring[1]["scope"], "relay");
        assert_eq!(ring[2]["scope"], "relay:data");
        assert!(ring[0]["at"].as_u64().unwrap() > 0);
    }

    #[test]
    fn debug_lines_only_with_the_flag_and_never_in_the_ring() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&lines);
        let sink: Sink = Arc::new(move |l: &str| seen.lock().unwrap().push(l.to_string()));
        let log = Log::with_debug(sink, true);
        log.debug("shown");
        assert!(lines.lock().unwrap()[0].ends_with(" DEBUG shown"));
        assert!(log.ring().is_empty());
        assert!(debug_flag("TRUE") && debug_flag("1") && debug_flag("Yes"));
        assert!(!debug_flag("on") && !debug_flag(""));
    }

    #[test]
    fn the_ring_cuts_extracts_and_redacts() {
        let (log, _lines) = capture();
        for i in 0..250 {
            log.info(&format!("line {i}"));
        }
        log.info(&"x".repeat(2100));
        log.info("[winhelper] started");
        log.info("[bad scope] kept");
        log.add_secret("short");
        log.add_secret("super-secret-relay-key");
        log.scope("relay").info("key super-secret-relay-key ok");
        let ring = log.ring();
        assert_eq!(ring.len(), 200);
        let long = ring[196]["msg"].as_str().unwrap();
        assert_eq!(js_len(long), 2001);
        assert!(long.ends_with('…'));
        assert_eq!(ring[197]["scope"], "winhelper");
        assert_eq!(ring[197]["msg"], "started");
        assert_eq!(ring[198]["scope"], "agent");
        assert_eq!(ring[198]["msg"], "[bad scope] kept");
        assert_eq!(ring[199]["msg"], "key [redacted] ok");
        assert_eq!(
            log.redact_literals("short super-secret-relay-key"),
            "short [redacted]"
        );
    }

    #[test]
    fn the_tap_gets_every_entry_but_debug() {
        let (log, _lines) = capture();
        let got = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&got);
        log.set_tap(Some(Arc::new(move |e: &Value| {
            seen.lock().unwrap().push(e.clone())
        })));
        log.scope("sync").warn("sync: server unreachable");
        log.debug("not this");
        let got = got.lock().unwrap().clone();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0]["scope"], "sync");
        assert_eq!(got[0]["level"], "WARN");
        assert_eq!(got[0]["msg"], "sync: server unreachable");
    }

    #[test]
    fn the_shared_redaction_vectors() {
        let doc: Value =
            serde_json::from_str(include_str!("../../../agent/test/vectors/redact.json")).unwrap();
        let cases = doc["cases"].as_array().unwrap();
        assert!(cases.len() >= 30);
        for case in cases {
            let input = case["in"].as_str().unwrap();
            let want = case["out"].as_str().unwrap();
            let secrets: Vec<String> = case["secrets"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|s| s.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let got = if case["patterns"] == false {
                replace_literals(input, &secrets)
            } else {
                redact_patterns(&replace_literals(input, &secrets))
            };
            assert_eq!(got, want, "{input}");
        }
    }

    #[test]
    fn local_time_is_known() {
        assert!(os::local_time(now_ms()).is_some());
        assert_ne!(stamp(), "0000-00-00 00:00:00");
    }
}
