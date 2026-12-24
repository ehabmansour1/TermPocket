//! `relay.json` (m67 §4.1, relayClient.js:79-200, relayAdmin.js:14-36): load, write with the
//! `.bak` rule, remove, the URL rule of `relay.set`, and the `/healthz` probe.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};
use url::Url;

use crate::jsonfile::{self, OValue};
use crate::util::{is_js_space, js_len, js_trim};

const RELAY_FILE: &str = "relay.json";
const MIN_KEY: usize = 32;
const MAX_KEY: usize = 256;
const MAX_URL: usize = 300;
/// A `/healthz` answer larger than this is not a relay's.
const MAX_HEALTH_BODY: usize = 1024 * 1024;

/// A valid `relay.json`. Never printed: it holds the key.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RelayCfg {
    /// `wss://…` (or `ws://` for local tests), trimmed, without trailing slashes.
    pub url: String,
    pub key: String,
    /// `default` is not `false`: the relay may make this PC its default machine.
    pub may_default: bool,
    /// Written by the app's `relay.set` (`"app": true`).
    pub app: bool,
    #[allow(dead_code)] // M7 (/status)
    pub file: PathBuf,
}

/// `^[0-9A-Za-z_-]{8,64}$`: a machine id the relay accepts in `?m=`.
pub(crate) fn valid_machine_id(id: &str) -> bool {
    let ok = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    (8..=64).contains(&id.len()) && id.bytes().all(ok)
}

fn relay_file(config_dir: &Path) -> PathBuf {
    config_dir.join(RELAY_FILE)
}

/// `^wss?://` (any case).
fn ws_scheme(u: &str) -> bool {
    let lower = u.get(..6).unwrap_or(u).to_ascii_lowercase();
    lower.starts_with("ws://") || lower.starts_with("wss://")
}

/// checkRelay: the url trimmed and without trailing `/`, the key; errors prefixed by `where_`.
fn check(
    url: Option<&OValue>,
    key: Option<&OValue>,
    where_: &str,
) -> Result<(String, String), String> {
    let text = |v: Option<&OValue>| match v {
        None | Some(OValue::Null) => String::new(),
        Some(v) => v.js_string(),
    };
    let url = text(url);
    let url = js_trim(&url).trim_end_matches('/').to_string();
    let key = text(key);
    if !ws_scheme(&url) {
        return Err(format!(
            "{where_}\"url\" must start with wss:// (or ws:// for local tests)"
        ));
    }
    if js_len(&key) < MIN_KEY {
        return Err(format!(
            "{where_}\"key\" missing or shorter than {MIN_KEY} characters"
        ));
    }
    Ok((url, key))
}

/// `relay.json`, or `None` when it does not exist or cannot be read; an error for an invalid file.
pub(crate) fn load(config_dir: &Path) -> Result<Option<RelayCfg>, String> {
    let file = relay_file(config_dir);
    let Ok(bytes) = std::fs::read(&file) else {
        return Ok(None);
    };
    let text = String::from_utf8_lossy(&bytes);
    let shown = file.display().to_string();
    let doc = jsonfile::parse(&text).map_err(|e| format!("{shown}: invalid JSON ({e})"))?;
    let (url, key) = check(doc.get("url"), doc.get("key"), &format!("{shown}: "))?;
    Ok(Some(RelayCfg {
        url,
        key,
        may_default: doc.get("default") != Some(&OValue::Bool(false)),
        app: doc.get("app") == Some(&OValue::Bool(true)),
        file,
    }))
}

/// An unreadable or invalid file counts as hand-made.
fn is_app_written(file: &Path) -> bool {
    let Ok(bytes) = std::fs::read(file) else {
        return false;
    };
    let doc = jsonfile::parse(&String::from_utf8_lossy(&bytes));
    doc.is_ok_and(|d| d.get("app") == Some(&OValue::Bool(true)))
}

/// Writes `relay.json` as `relay.set` does: an existing file is copied to `relay.json.bak` (0600)
/// unless it is app-written and a `.bak` exists (a hand-made `.bak` survives); then
/// `{url, key, default?: false, app: true}` atomically.
pub(crate) fn write(
    config_dir: &Path,
    url: &str,
    key: &str,
    may_default: bool,
) -> Result<RelayCfg, String> {
    let url_v = OValue::Str(url.to_string());
    let key_v = OValue::Str(key.to_string());
    let (url, key) = check(Some(&url_v), Some(&key_v), "")?;
    let file = relay_file(config_dir);
    let shown = config_dir.display();
    std::fs::create_dir_all(config_dir).map_err(|e| format!("cannot create {shown}: {e}"))?;
    let bak = config_dir.join(format!("{RELAY_FILE}.bak"));
    if file.exists() && !(is_app_written(&file) && bak.exists()) {
        std::fs::copy(&file, &bak).map_err(|e| format!("cannot copy {}: {e}", file.display()))?;
        protect(&bak);
    }
    let mut fields = vec![
        ("url".to_string(), OValue::Str(url.clone())),
        ("key".to_string(), OValue::Str(key.clone())),
    ];
    if !may_default {
        fields.push(("default".to_string(), OValue::Bool(false)));
    }
    fields.push(("app".to_string(), OValue::Bool(true)));
    jsonfile::write_atomic(&file, &OValue::Obj(fields))?;
    Ok(RelayCfg {
        url,
        key,
        may_default,
        app: true,
        file,
    })
}

#[cfg(unix)]
fn protect(file: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn protect(_file: &Path) {}

/// Renames `relay.json` to `relay.json.removed`; `Ok(false)` when there is none.
pub(crate) fn remove(config_dir: &Path) -> Result<bool, String> {
    let file = relay_file(config_dir);
    let removed = config_dir.join(format!("{RELAY_FILE}.removed"));
    match std::fs::rename(&file, &removed) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("cannot rename {}: {e}", file.display())),
    }
}

/// `wss://host[:port]` (no user info, path, query or fragment; ≤ 300 characters), or `None`.
pub(crate) fn normalize_url(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    let text = js_trim(text).trim_end_matches('/');
    if text.is_empty() || js_len(text) > MAX_URL || !ws_scheme(text) {
        return None;
    }
    let u = Url::parse(text).ok()?;
    if u.scheme() != "wss" && u.scheme() != "ws" {
        return None;
    }
    let path_ok = u.path().is_empty() || u.path() == "/";
    let query = u.query().is_some_and(|q| !q.is_empty());
    let fragment = u.fragment().is_some_and(|f| !f.is_empty());
    if !u.username().is_empty() || u.password().is_some() || query || fragment || !path_ok {
        return None;
    }
    let host = u.host_str().filter(|h| !h.is_empty())?;
    let port = u.port().map(|p| format!(":{p}")).unwrap_or_default();
    Some(format!("{}://{host}{port}", u.scheme()))
}

/// The https (or http) origin of a ws(s) url (`new URL(url.replace(/^ws/i, 'http')).origin`).
pub(crate) fn http_origin(url: &str) -> Option<String> {
    let url = js_trim(url);
    let swapped = if url.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("ws")) {
        format!("http{}", &url[2..])
    } else {
        url.to_string()
    };
    let u = Url::parse(&swapped).ok()?;
    if u.scheme() != "http" && u.scheme() != "https" {
        return None;
    }
    Some(u.origin().ascii_serialization())
}

/// The public `host[:port]` of a relay url (Node's `PUBLIC_HOST`).
pub(crate) fn public_host(url: &str) -> Option<String> {
    let origin = http_origin(url)?;
    let u = Url::parse(&origin).ok()?;
    Some(crate::tls::authority(&u))
}

/// What `/healthz` says.
#[allow(dead_code)] // ok, online, lastSeen: M7 (self-test)
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Health {
    pub ok: bool,
    pub version: String,
    pub multi: bool,
    pub online: Option<bool>,
    pub last_seen: Option<f64>,
}

impl Health {
    #[allow(dead_code)] // M7 (self-test)
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "ok": self.ok,
            "version": self.version,
            "multi": self.multi,
            "online": self.online,
            "lastSeen": self.last_seen,
        })
    }
}

/// `GET <origin>/healthz[?m=<id>]` with `Accept: application/json`, no redirects, within `timeout`.
/// The error texts are relayClient.js's.
pub(crate) async fn probe(
    client: &reqwest::Client,
    url: &str,
    machine_id: Option<&str>,
    timeout: Duration,
) -> Result<Health, String> {
    let Some(base) = http_origin(url) else {
        return Err("not a valid relay address".to_string());
    };
    let m = machine_id.filter(|m| valid_machine_id(m));
    let target = match m {
        Some(m) => format!("{base}/healthz?m={}", crate::util::encode_uri_component(m)),
        None => format!("{base}/healthz"),
    };
    let secs = crate::util::round_secs(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX));
    let work = fetch_health(client, &target);
    match tokio::time::timeout(timeout, work).await {
        Ok(result) => result,
        Err(_) => Err(format!("no answer within {secs} s")),
    }
}

async fn fetch_health(client: &reqwest::Client, target: &str) -> Result<Health, String> {
    let request = client.get(target).header("Accept", "application/json");
    let mut res = request.send().await.map_err(|e| network_error(&e))?;
    let status = res.status();
    if status.is_redirection() {
        return Err("unexpected redirect".to_string());
    }
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    let not_json = || "the answer is not a TermPocket relay's (no JSON from /healthz)".to_string();
    let mut body = Vec::new();
    loop {
        match res.chunk().await {
            Ok(Some(chunk)) => {
                body.extend_from_slice(&chunk);
                if body.len() > MAX_HEALTH_BODY {
                    return Err(not_json());
                }
            }
            Ok(None) => break,
            Err(_) => return Err(not_json()),
        }
    }
    let doc: Value = serde_json::from_slice(&body).map_err(|_| not_json())?;
    let not_relay = || "the answer is not a TermPocket relay's".to_string();
    let Some(obj) = doc.as_object() else {
        return Err(not_relay());
    };
    let Some(version) = obj.get("relay").and_then(Value::as_str) else {
        return Err(not_relay());
    };
    let online = obj
        .get("online")
        .and_then(Value::as_bool)
        .or_else(|| obj.get("pcOnline").and_then(Value::as_bool));
    Ok(Health {
        ok: obj.get("ok") == Some(&Value::Bool(true)),
        version: version.to_string(),
        multi: obj.get("multi") == Some(&Value::Bool(true)),
        online,
        last_seen: obj.get("lastSeen").and_then(Value::as_f64),
    })
}

/// The cause of a failed request: an I/O error's code-like text, the innermost message, or
/// `network error`.
fn network_error(e: &reqwest::Error) -> String {
    use std::error::Error as _;
    let mut source = e.source();
    let mut innermost = None;
    while let Some(s) = source {
        if let Some(io) = s.downcast_ref::<std::io::Error>() {
            return crate::tls::io_code(io).map_or_else(|| io.to_string(), String::from);
        }
        innermost = Some(s.to_string());
        source = s.source();
    }
    innermost.unwrap_or_else(|| {
        let text = e.to_string();
        if text.trim().is_empty() {
            "network error".to_string()
        } else {
            text
        }
    })
}

/// A relay key `relay.set` accepts: 32–256 characters without whitespace.
pub(crate) fn valid_key(key: &str) -> bool {
    let n = js_len(key);
    (MIN_KEY..=MAX_KEY).contains(&n) && !key.chars().any(is_js_space)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("tp-door-relaycfg-{name}-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn vectors() -> Value {
        serde_json::from_str(include_str!(
            "../../../agent/test/vectors/relay-config.json"
        ))
        .unwrap()
    }

    #[test]
    fn load_vectors() {
        let doc = vectors();
        let cases = doc["cases"]["load"].as_array().unwrap();
        assert!(!cases.is_empty());
        for (i, case) in cases.iter().enumerate() {
            let dir = temp(&format!("load-{i}"));
            let file = dir.join("relay.json");
            if let Some(text) = case["file"].as_str() {
                std::fs::write(&file, text).unwrap();
            }
            let got = load(&dir);
            let shown = file.display().to_string();
            match case.get("error").and_then(Value::as_str) {
                Some(want) => {
                    let e = got.err().unwrap_or_default();
                    let want = want.replace("<file>", &shown);
                    assert!(e.starts_with(&want), "case {i}: {e} vs {want}");
                }
                None if case["result"].is_null() => assert!(got.unwrap().is_none(), "case {i}"),
                None => {
                    let cfg = got.unwrap().unwrap();
                    let want = &case["result"];
                    assert_eq!(cfg.url, want["url"].as_str().unwrap(), "case {i}");
                    assert_eq!(cfg.key, want["key"].as_str().unwrap(), "case {i}");
                    assert_eq!(cfg.may_default, want["mayDefault"] == true, "case {i}");
                    assert_eq!(cfg.app, want["app"] == true, "case {i}");
                }
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn normalize_vectors() {
        let doc = vectors();
        for case in doc["cases"]["normalize"].as_array().unwrap() {
            let got = normalize_url(&case["in"]);
            assert_eq!(got.as_deref(), case["out"].as_str(), "{}", case["in"]);
        }
    }

    #[test]
    fn key_vectors() {
        let doc = vectors();
        for case in doc["cases"]["key"].as_array().unwrap() {
            let key = case["in"].as_str().unwrap();
            assert_eq!(valid_key(key), case["ok"] == true, "{key}");
        }
    }

    #[test]
    fn write_keeps_a_hand_made_bak_and_remove_renames() {
        let dir = temp("write");
        let key = "k".repeat(40);
        let file = dir.join("relay.json");
        let bak = dir.join("relay.json.bak");
        // No relay.json yet: no .bak.
        let cfg = write(&dir, " wss://pc.example.com/ ", &key, false).unwrap();
        assert_eq!(cfg.url, "wss://pc.example.com");
        assert!(!bak.exists());
        let text = std::fs::read_to_string(&file).unwrap();
        let want = format!(
            "{{\n  \"url\": \"wss://pc.example.com\",\n  \"key\": \"{key}\",\n  \"default\": false,\n  \"app\": true\n}}\n"
        );
        assert_eq!(text, want);
        // An app-written file without a .bak is copied once.
        write(&dir, "wss://pc.example.com", &key, true).unwrap();
        assert!(bak.exists());
        // A hand-made .bak survives later app writes.
        std::fs::write(&bak, "hand-made").unwrap();
        write(&dir, "wss://other.example.com", &key, true).unwrap();
        assert_eq!(std::fs::read_to_string(&bak).unwrap(), "hand-made");
        let loaded = load(&dir).unwrap().unwrap();
        assert!(loaded.app && loaded.may_default);
        assert_eq!(loaded.url, "wss://other.example.com");
        // A hand-made relay.json is copied over the .bak.
        std::fs::write(&file, "{\"url\":\"wss://hand.example.com\",\"key\":\"x\"}").unwrap();
        write(&dir, "wss://pc.example.com", &key, true).unwrap();
        assert!(std::fs::read_to_string(&bak)
            .unwrap()
            .contains("hand.example.com"));
        assert!(write(&dir, "https://pc.example.com", &key, true).is_err());
        assert!(write(&dir, "wss://pc.example.com", "short", true).is_err());
        assert!(remove(&dir).unwrap());
        assert!(dir.join("relay.json.removed").exists());
        assert!(!remove(&dir).unwrap());
        assert!(load(&dir).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn origins_and_machine_ids() {
        assert_eq!(
            http_origin("wss://pc.example.com").as_deref(),
            Some("https://pc.example.com")
        );
        assert_eq!(
            http_origin("WS://127.0.0.1:8080/x").as_deref(),
            Some("http://127.0.0.1:8080")
        );
        let origin = http_origin("wss://pc.example.com:443");
        assert_eq!(origin.as_deref(), Some("https://pc.example.com"));
        assert_eq!(http_origin("nope"), None);
        let host = public_host("wss://pc.example.com:8443");
        assert_eq!(host.as_deref(), Some("pc.example.com:8443"));
        assert_eq!(
            public_host("ws://127.0.0.1:80").as_deref(),
            Some("127.0.0.1")
        );
        assert!(valid_machine_id("01ABCDEFGH"));
        assert!(!valid_machine_id("short"));
        assert!(!valid_machine_id("has space1"));
    }
}
