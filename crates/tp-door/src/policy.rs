//! The Host and Origin policy (m67 §6.3; server.js:197-326, PROTOCOL §1.1): which names this PC
//! answers to (DNS rebinding guard) and which browser origins may open a WebSocket.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use url::Url;

use crate::config::RuntimeConfig;
use crate::util::{lock, now_ms};

/// The desktop app's own origins (accepted on `/ws` only, by exact string).
pub(crate) const DESKTOP_APP_ORIGINS: [&str; 3] = [
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
];
/// How long the relay.json host name is cached.
const RELAY_CACHE_MS: u64 = 10_000;

/// The runtime `publicUrl` (routes.rs), read when needed.
pub(crate) type UrlFn = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// A parsed `Host` header: lower-case `hostname` without brackets or one trailing dot, and
/// `host` (re-bracketed for IPv6, plus `:port` when given).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostParts {
    pub hostname: String,
    pub host: String,
}

/// `HOST_RE` of server.js:197: `^(?:\[[0-9a-fA-F:.]+\]|[A-Za-z0-9._-]+)(?::\d{1,5})?$`.
fn host_shape(value: &str) -> bool {
    fn port_ok(p: &str) -> bool {
        (1..=5).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit())
    }
    if let Some(rest) = value.strip_prefix('[') {
        let Some((inner, tail)) = rest.split_once(']') else {
            return false;
        };
        let hex = |b: u8| b.is_ascii_hexdigit() || b == b':' || b == b'.';
        let inner_ok = !inner.is_empty() && inner.bytes().all(hex);
        return inner_ok && (tail.is_empty() || tail.strip_prefix(':').is_some_and(port_ok));
    }
    let (name, port) = match value.split_once(':') {
        Some((n, p)) => (n, Some(p)),
        None => (value, None),
    };
    let name_char = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    let name_ok = !name.is_empty() && name.bytes().all(name_char);
    name_ok && port.is_none_or(port_ok)
}

/// `parseHostHeader`.
pub(crate) fn parse_host_header(value: Option<&str>) -> Option<HostParts> {
    let value = value?;
    if !host_shape(value) {
        return None;
    }
    let (hostname, port) = if let Some(rest) = value.strip_prefix('[') {
        let (inner, tail) = rest.split_once(']')?;
        (inner, tail.strip_prefix(':').unwrap_or_default())
    } else {
        match value.rsplit_once(':') {
            Some((n, p)) => (n, p),
            None => (value, ""),
        }
    };
    let lower = hostname.to_lowercase();
    let hostname = lower.strip_suffix('.').unwrap_or(&lower).to_string();
    if hostname.is_empty() {
        return None;
    }
    let shown = if hostname.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{hostname}]")
    } else {
        hostname.clone()
    };
    let host = if port.is_empty() {
        shown
    } else {
        format!("{shown}:{port}")
    };
    Some(HostParts { hostname, host })
}

/// `urlHostname`: the lower-case hostname of a URL, without brackets or one trailing dot; ""
/// when it does not parse.
pub(crate) fn url_hostname(u: &str) -> String {
    let Ok(url) = Url::parse(u) else {
        return String::new();
    };
    let h = url.host_str().unwrap_or_default().to_lowercase();
    let h = h.strip_prefix('[').unwrap_or(&h);
    let h = h.strip_suffix(']').unwrap_or(h);
    h.strip_suffix('.').unwrap_or(h).to_string()
}

/// WHATWG `url.host`: the host plus `:port` when it is not the scheme's default.
fn url_host(u: &Url) -> String {
    let h = u.host_str().unwrap_or_default();
    match u.port() {
        Some(p) => format!("{h}:{p}"),
        None => h.to_string(),
    }
}

/// The name in relay.json's `url` (`ws` → `http`), or "".
fn relay_hostname(dir: &std::path::Path) -> String {
    let Ok(text) = std::fs::read_to_string(dir.join("relay.json")) else {
        return String::new();
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return String::new();
    };
    let url = v.get("url").and_then(serde_json::Value::as_str);
    let url = url.unwrap_or_default();
    let url = match url.get(..2) {
        Some(ws) if ws.eq_ignore_ascii_case("ws") => format!("http{}", &url[2..]),
        _ => url.to_string(),
    };
    url_hostname(&url)
}

/// The policy (`FrontDoor::policy()`).
pub(crate) struct Policy {
    /// `os.hostname()`, lower-case.
    machine: String,
    config_dir: Option<PathBuf>,
    allowed_hosts: Vec<String>,
    runtime_url: Option<UrlFn>,
    public_url: Mutex<Option<String>>,
    relay: Mutex<Option<(u64, Vec<String>)>>,
}

impl Policy {
    /// The policy of a running door: `machine` is this PC's real host name (not the demo one).
    pub(crate) fn new(cfg: &RuntimeConfig, machine: &str) -> Policy {
        let routes = Arc::clone(&cfg.routes);
        let runtime: UrlFn = Arc::new(move || routes.public_url());
        Policy::with_parts(
            machine,
            Some(cfg.config_dir.clone()),
            cfg.allowed_hosts.clone(),
            Some(runtime),
        )
    }

    /// A policy from its parts (tests).
    pub(crate) fn with_parts(
        machine: &str,
        config_dir: Option<PathBuf>,
        allowed_hosts: Vec<String>,
        runtime_url: Option<UrlFn>,
    ) -> Policy {
        Policy {
            machine: machine.to_lowercase(),
            config_dir,
            allowed_hosts,
            runtime_url,
            public_url: Mutex::new(None),
            relay: Mutex::new(None),
        }
    }

    /// Forget the cached relay host (relay.set wrote a new relay.json).
    pub(crate) fn invalidate(&self) {
        *lock(&self.relay) = None;
    }

    /// A public URL to accept besides the runtime one (index.js mutates `config.publicUrl`).
    pub(crate) fn set_public_url(&self, url: Option<String>) {
        *lock(&self.public_url) = url;
    }

    fn relay_hosts(&self) -> Vec<String> {
        let now = now_ms();
        let mut cache = lock(&self.relay);
        if let Some((at, hosts)) = cache.as_ref() {
            if now.saturating_sub(*at) < RELAY_CACHE_MS {
                return hosts.clone();
            }
        }
        let mut hosts = Vec::new();
        if let Some(dir) = &self.config_dir {
            let h = relay_hostname(dir);
            if !h.is_empty() {
                hosts.push(h);
            }
        }
        *cache = Some((now, hosts.clone()));
        hosts
    }

    /// `configuredHosts`: the public URL's name, `allowedHosts`, the relay's name.
    pub(crate) fn configured_hosts(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut add = |h: String| {
            if !h.is_empty() && !out.contains(&h) {
                out.push(h);
            }
        };
        let runtime = self.runtime_url.as_ref().and_then(|f| f());
        let explicit = lock(&self.public_url).clone();
        for u in [runtime, explicit].into_iter().flatten() {
            add(url_hostname(&u));
        }
        for v in &self.allowed_hosts {
            let v = crate::util::js_trim(v);
            if v.is_empty() {
                continue;
            }
            if v.contains("://") {
                add(url_hostname(v));
            } else if let Some(p) = parse_host_header(Some(v)) {
                add(p.hostname);
            }
        }
        for h in self.relay_hosts() {
            add(h);
        }
        out
    }

    /// `isAllowedHostname`: could a browser have reached us under this name without DNS
    /// rebinding?
    pub(crate) fn is_allowed_hostname(&self, name: &str) -> bool {
        if name.is_empty() {
            return false;
        }
        if name.parse::<IpAddr>().is_ok() {
            return true;
        }
        if name == "localhost" || name.ends_with(".localhost") || name.ends_with(".ts.net") {
            return true;
        }
        let m = &self.machine;
        if !m.is_empty() && (name == m || name.strip_suffix(".local") == Some(m.as_str())) {
            return true;
        }
        self.configured_hosts().iter().any(|h| h == name)
    }

    /// `checkHost`: the Host header names this PC → its parts.
    pub(crate) fn check_host(&self, host: Option<&str>) -> Option<HostParts> {
        parse_host_header(host).filter(|h| self.is_allowed_hostname(&h.hostname))
    }

    /// `isLoopbackHost`: the Host is `localhost`, `127.0.0.1` or `[::1]`.
    pub(crate) fn is_loopback_host(host: Option<&str>) -> bool {
        let h = parse_host_header(host);
        h.is_some_and(|h| matches!(h.hostname.as_str(), "localhost" | "127.0.0.1" | "::1"))
    }

    /// `checkOrigin` for an upgrade on `pathname`: `fwd_host` is `X-Forwarded-Host`, honoured only
    /// from a loopback peer.
    pub(crate) fn check_origin(&self, req: &OriginReq<'_>) -> bool {
        let Some(origin) = req.origin else {
            return true;
        };
        if req.pathname == "/ws" && DESKTOP_APP_ORIGINS.contains(&origin) {
            return true;
        }
        let Ok(u) = Url::parse(origin) else {
            return false;
        };
        if !matches!(u.scheme(), "http" | "https") {
            return false;
        }
        let o_host = url_host(&u).to_lowercase();
        if parse_host_header(req.host).is_some_and(|h| h.host == o_host) {
            return true;
        }
        if req.loopback {
            if let Some(fwd) = req.fwd_host {
                let first = fwd.split(',').next().map(crate::util::js_trim);
                if let Some(f) = parse_host_header(first) {
                    if f.host == o_host && self.is_allowed_hostname(&f.hostname) {
                        return true;
                    }
                }
            }
        }
        let name = url_hostname(u.as_str());
        self.configured_hosts().contains(&name)
    }
}

/// What `checkOrigin` reads of an upgrade request.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct OriginReq<'a> {
    pub origin: Option<&'a str>,
    pub host: Option<&'a str>,
    pub fwd_host: Option<&'a str>,
    /// The socket peer is loopback.
    pub loopback: bool,
    pub pathname: &'a str,
}

/// `monitorOriginOk`: a browser Origin on a monitor request must be `http:` and this same host.
pub(crate) fn monitor_origin_ok(origin: Option<&str>, host: Option<&str>) -> bool {
    let Some(origin) = origin else {
        return true;
    };
    let Ok(u) = Url::parse(origin) else {
        return false;
    };
    let Some(h) = parse_host_header(host) else {
        return false;
    };
    u.scheme() == "http" && url_host(&u).to_lowercase() == h.host
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn parts(v: &str) -> Option<(String, String)> {
        parse_host_header(Some(v)).map(|h| (h.hostname, h.host))
    }

    fn s(a: &str, b: &str) -> Option<(String, String)> {
        Some((a.to_string(), b.to_string()))
    }

    #[test]
    fn host_headers() {
        let want = s("example.com", "example.com:8765");
        assert_eq!(parts("Example.COM:8765"), want);
        assert_eq!(parts("pc.local."), s("pc.local", "pc.local"));
        assert_eq!(parts("[::1]:8765"), s("::1", "[::1]:8765"));
        assert_eq!(parts("[FE80::1]"), s("fe80::1", "[fe80::1]"));
        assert_eq!(parts("[1.2.3.4]:80"), s("1.2.3.4", "1.2.3.4:80"));
        assert_eq!(parts("127.0.0.1"), s("127.0.0.1", "127.0.0.1"));
        let bad = ["", ".", "a:b", "a:123456", "a b", "::1"];
        let worse = ["[::1", "[]", "[::1]x", "é.com", "a:"];
        for b in bad.into_iter().chain(worse) {
            assert_eq!(parts(b), None, "{b:?}");
        }
        assert_eq!(parse_host_header(None), None);
    }

    fn temp(name: &str) -> PathBuf {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("tp-door-policy-{name}-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn allowed_names() {
        let dir = temp("names");
        let relay = "\u{feff}{\"url\":\"WSS://Relay.Example.com/x\"}";
        std::fs::write(dir.join("relay.json"), relay).unwrap();
        let allowed = vec![
            " https://Manual.Example.com:8443/ ".to_string(),
            "lan-name:8765".to_string(),
            "".to_string(),
        ];
        let public: UrlFn = Arc::new(|| Some("https://pc.example.com".to_string()));
        let p = Policy::with_parts("My-PC", Some(dir.clone()), allowed, Some(public));
        for ok in [
            "127.0.0.1",
            "::1",
            "10.1.2.3",
            "localhost",
            "app.localhost",
            "pc.tail1.ts.net",
            "my-pc",
            "my-pc.local",
            "pc.example.com",
            "manual.example.com",
            "lan-name",
            "relay.example.com",
        ] {
            assert!(p.is_allowed_hostname(ok), "{ok}");
        }
        let bad = ["", "evil.com", "my-pc.evil.com", "example.com"];
        for bad in bad.into_iter().chain(["localhost.evil.com"]) {
            assert!(!p.is_allowed_hostname(bad), "{bad}");
        }
        assert!(p.check_host(Some("my-pc:8765")).is_some());
        assert!(p.check_host(Some("evil.com")).is_none());
        assert!(p.check_host(None).is_none());
        p.set_public_url(Some("https://other.example.net".to_string()));
        assert!(p.is_allowed_hostname("other.example.net"));
        // The relay name is cached until invalidate().
        std::fs::remove_file(dir.join("relay.json")).unwrap();
        assert!(p.is_allowed_hostname("relay.example.com"));
        p.invalidate();
        assert!(!p.is_allowed_hostname("relay.example.com"));
        assert!(Policy::is_loopback_host(Some("LOCALHOST:1")));
        assert!(Policy::is_loopback_host(Some("[::1]")));
        assert!(!Policy::is_loopback_host(Some("127.0.0.2")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn origins() {
        let p = Policy::with_parts("pc", None, vec!["https://pc.example.com".to_string()], None);
        let req = |origin: &'static str, host: &'static str| OriginReq {
            origin: Some(origin),
            host: Some(host),
            pathname: "/ws",
            ..OriginReq::default()
        };
        assert!(p.check_origin(&OriginReq::default()));
        assert!(p.check_origin(&req("tauri://localhost", "127.0.0.1:8765")));
        assert!(!p.check_origin(&OriginReq {
            pathname: "/vscode",
            ..req("tauri://localhost", "127.0.0.1:8765")
        }));
        assert!(!p.check_origin(&req("TAURI://localhost", "127.0.0.1:8765")));
        assert!(p.check_origin(&req("http://127.0.0.1:8765", "127.0.0.1:8765")));
        assert!(p.check_origin(&req("http://LOCALHOST:8765", "localhost:8765")));
        assert!(!p.check_origin(&req("http://localhost:8766", "localhost:8765")));
        // The default port is not part of the origin's host.
        assert!(!p.check_origin(&req("http://pc:80", "pc:80")));
        assert!(p.check_origin(&req("http://pc", "pc")));
        assert!(p.check_origin(&req("https://pc.example.com", "127.0.0.1:8765")));
        assert!(!p.check_origin(&req("https://evil.com", "127.0.0.1:8765")));
        assert!(!p.check_origin(&req("null", "127.0.0.1:8765")));
        assert!(!p.check_origin(&req("ftp://pc", "pc")));
        // X-Forwarded-Host from a loopback proxy, for an allowed name only.
        let fwd = OriginReq {
            fwd_host: Some("pc.tail1.ts.net, x"),
            loopback: true,
            ..req("https://pc.tail1.ts.net", "127.0.0.1:8765")
        };
        assert!(p.check_origin(&fwd));
        assert!(!p.check_origin(&OriginReq {
            loopback: false,
            ..fwd
        }));
        let evil = OriginReq {
            fwd_host: Some("evil.com"),
            ..req("https://evil.com", "127.0.0.1:8765")
        };
        assert!(!p.check_origin(&OriginReq {
            loopback: true,
            ..evil
        }));
    }

    #[test]
    fn monitor_origins() {
        assert!(monitor_origin_ok(None, Some("127.0.0.1:8765")));
        assert!(monitor_origin_ok(
            Some("http://127.0.0.1:8765"),
            Some("127.0.0.1:8765")
        ));
        assert!(!monitor_origin_ok(
            Some("https://127.0.0.1:8765"),
            Some("127.0.0.1:8765")
        ));
        assert!(!monitor_origin_ok(
            Some("http://localhost:8765"),
            Some("127.0.0.1:8765")
        ));
        assert!(!monitor_origin_ok(Some("null"), Some("127.0.0.1:8765")));
    }

    #[test]
    fn url_names() {
        assert_eq!(url_hostname("https://[::1]:8443/"), "::1");
        assert_eq!(url_hostname("https://PC.Example.com./x"), "pc.example.com");
        assert_eq!(url_hostname("not a url"), "");
    }

    /// agent/test/vectors/host-policy.json (m67 §11.2; shared with core.test.mjs); `peers` is
    /// checked in peer.rs.
    #[test]
    fn the_shared_host_policy_vectors() {
        let text = include_str!("../../../agent/test/vectors/host-policy.json");
        let doc: Value = serde_json::from_str(text).unwrap();
        let cases = &doc["cases"];
        let ctx = &cases["context"][0];
        let dir = temp("vectors");
        let relay = json!({"url": ctx["relayUrl"]}).to_string();
        std::fs::write(dir.join("relay.json"), relay).unwrap();
        let mut allowed = Vec::new();
        for v in ctx["config"]["allowedHosts"].as_array().unwrap() {
            allowed.push(v.as_str().unwrap().to_string());
        }
        let machine = ctx["hostname"].as_str().unwrap();
        let p = Policy::with_parts(machine, Some(dir.clone()), allowed, None);
        p.set_public_url(ctx["config"]["publicUrl"].as_str().map(str::to_string));
        for c in cases["hosts"].as_array().unwrap() {
            let ok = p.check_host(c["host"].as_str()).is_some();
            assert_eq!(ok, c["allowed"], "{c}");
        }
        for c in cases["loopbackHosts"].as_array().unwrap() {
            let ok = Policy::is_loopback_host(c["host"].as_str());
            assert_eq!(ok, c["loopback"], "{c}");
        }
        for c in cases["parseHost"].as_array().unwrap() {
            let out = &c["out"];
            let want = match (out["hostname"].as_str(), out["host"].as_str()) {
                (Some(hostname), Some(host)) => s(hostname, host),
                _ => None,
            };
            assert_eq!(parts(c["in"].as_str().unwrap()), want, "{c}");
        }
        for c in cases["origins"].as_array().unwrap() {
            let req = OriginReq {
                origin: c["origin"].as_str(),
                host: c["host"].as_str(),
                fwd_host: c["headers"]["x-forwarded-host"].as_str(),
                loopback: crate::peer::is_loopback(c["peer"].as_str().unwrap()),
                pathname: c["path"].as_str().unwrap(),
            };
            assert_eq!(p.check_origin(&req), c["ok"], "{c}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
