//! Who is on the other end of a request (m67 §6.4; server.js:113-191, 575): the peer address as
//! Node prints it, the remote IP behind a local reverse proxy, the "this PC" test, the `via`
//! label and the rate-limit key. Headers are read as Node sees them (latin1, repeated values
//! joined with ", ").

use http::HeaderMap;

use crate::policy::{parse_host_header, Policy};

/// The headers a reverse proxy (tailscale serve, the relay bridge, nginx…) may add.
const PROXY_HEADERS: [&str; 6] = [
    "x-forwarded-for",
    "forwarded",
    "x-real-ip",
    "tailscale-user-login",
    "x-forwarded-host",
    "x-termpocket-via",
];

/// Headers Node keeps only once (the first value wins), per `http.IncomingMessage.headers`.
const SINGLE: [&str; 18] = [
    "age",
    "authorization",
    "content-length",
    "content-type",
    "etag",
    "expires",
    "from",
    "host",
    "if-modified-since",
    "if-unmodified-since",
    "last-modified",
    "location",
    "max-forwards",
    "proxy-authorization",
    "referer",
    "retry-after",
    "server",
    "user-agent",
];

/// A header as Node's `req.headers[name]`: bytes read as latin1, repeated values joined with
/// ", " (the first one only for the headers Node keeps once); None when absent.
pub(crate) fn node_header(h: &HeaderMap, name: &str) -> Option<String> {
    let mut out: Option<String> = None;
    for v in h.get_all(name) {
        let text: String = v.as_bytes().iter().map(|&b| char::from(b)).collect();
        match out.as_mut() {
            None => out = Some(text),
            Some(_) if SINGLE.contains(&name) => break,
            Some(o) => {
                o.push_str(", ");
                o.push_str(&text);
            }
        }
    }
    out
}

/// `normalizeIp`: trimmed; an IPv4-mapped IPv6 form loses its `::ffff:` prefix.
pub(crate) fn normalize_ip(addr: &str) -> String {
    let a = crate::util::js_trim(addr);
    match a.strip_prefix("::ffff:") {
        Some(v4) if a.contains('.') => v4.to_string(),
        _ => a.to_string(),
    }
}

/// `isLoopback`: `::1`, `localhost` or `127.*` (after [`normalize_ip`]).
pub(crate) fn is_loopback(addr: &str) -> bool {
    let a = normalize_ip(addr);
    a == "::1" || a == "localhost" || a.starts_with("127.")
}

/// A request's peer, classified once (the upgrade, the gate and pairing read it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PeerInfo {
    /// The socket's peer address as Node prints it ([`normalize_ip`]), or "".
    pub peer: String,
    /// `remoteIpOf`: the last `X-Forwarded-For` hop behind a loopback proxy, else the peer, else
    /// `unknown`.
    pub remote_ip: String,
    /// `relay`, `tailscale` or `direct` (a label only); pairing gets `local` for this PC.
    pub via: &'static str,
    /// The peer is loopback.
    pub loopback: bool,
    /// Loopback peer with `X-Forwarded-For` or `Tailscale-User-Login`.
    pub proxied: bool,
    /// `isDirectLocalRequest`: loopback and not proxied (the `/pair` rule).
    pub direct_local: bool,
    /// `isDirectLoopbackNoProxy`: loopback and no proxy header at all (the monitor rule).
    pub direct_no_proxy: bool,
    /// This PC itself (m3 D7): direct loopback, no proxy header, a loopback Host.
    pub trusted_local: bool,
}

impl PeerInfo {
    /// Classifies a request from `peer` (a socket address's IP text) with headers `h`.
    pub(crate) fn classify(peer: &str, h: &HeaderMap) -> PeerInfo {
        let peer = normalize_ip(peer);
        let loopback = is_loopback(&peer);
        let xff = node_header(h, "x-forwarded-for");
        let ts_login = h.contains_key("tailscale-user-login");
        let mut remote_ip = if peer.is_empty() {
            "unknown".to_string()
        } else {
            peer.clone()
        };
        if loopback {
            let blank = |x: &&str| crate::util::js_trim(x).is_empty();
            if let Some(x) = xff.as_deref().filter(|x| !blank(x)) {
                let hops = x.split(',').map(normalize_ip);
                let hops: Vec<String> = hops.filter(|s| !s.is_empty()).collect();
                if let Some(last) = hops.last() {
                    remote_ip = last.clone();
                }
            }
        }
        let proxied = loopback && (xff.is_some() || ts_login);
        let direct_no_proxy = loopback && !PROXY_HEADERS.iter().any(|n| h.contains_key(*n));
        let host = node_header(h, "host");
        let relay = node_header(h, "x-termpocket-via");
        let relay = relay.is_some_and(|v| v.to_lowercase() == "relay");
        let ts_name = parse_host_header(host.as_deref());
        let ts_name = ts_name.is_some_and(|p| p.hostname.ends_with(".ts.net"));
        let via = if loopback && relay {
            "relay"
        } else if (loopback && ts_login) || ts_name {
            "tailscale"
        } else {
            "direct"
        };
        PeerInfo {
            remote_ip,
            via,
            loopback,
            proxied,
            direct_local: loopback && !proxied,
            direct_no_proxy,
            trusted_local: direct_no_proxy && Policy::is_loopback_host(host.as_deref()),
            peer,
        }
    }

    /// `rateLimitKey`: proxied → `fwd:<remote_ip>`; a direct loopback `/vscode` → `local:vscode`;
    /// else the peer (or `unknown`).
    pub(crate) fn rate_key(&self, vscode: bool) -> String {
        if self.proxied {
            return format!("fwd:{}", self.remote_ip);
        }
        if vscode && self.loopback {
            return "local:vscode".to_string();
        }
        if self.peer.is_empty() {
            "unknown".to_string()
        } else {
            self.peer.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    fn headers(list: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in list {
            h.append(*k, HeaderValue::from_static(v));
        }
        h
    }

    #[test]
    fn addresses_as_node_prints_them() {
        assert_eq!(normalize_ip(" ::ffff:127.0.0.1 "), "127.0.0.1");
        assert_eq!(normalize_ip("::ffff:abcd"), "::ffff:abcd");
        assert!(is_loopback("::ffff:127.0.0.2"));
        assert!(is_loopback("::1"));
        assert!(is_loopback("localhost"));
        assert!(!is_loopback("192.168.1.2"));
        assert!(!is_loopback("::2"));
    }

    #[test]
    fn this_pc_and_proxies() {
        let p = PeerInfo::classify("127.0.0.1", &headers(&[("host", "127.0.0.1:8765")]));
        assert!(p.trusted_local && p.direct_local && p.direct_no_proxy && !p.proxied);
        assert_eq!((p.remote_ip.as_str(), p.via), ("127.0.0.1", "direct"));
        assert_eq!(p.rate_key(false), "127.0.0.1");
        assert_eq!(p.rate_key(true), "local:vscode");
        // A LAN name is not "this PC", even from loopback.
        let p = PeerInfo::classify("::1", &headers(&[("host", "my-pc:8765")]));
        assert!(!p.trusted_local && p.direct_no_proxy);
        // Behind tailscale serve: the last hop, keyed apart.
        let h = headers(&[
            ("host", "pc.tail1234.ts.net"),
            ("x-forwarded-for", "1.1.1.1, ::ffff:100.64.0.7"),
            ("tailscale-user-login", "someone"),
        ]);
        let p = PeerInfo::classify("127.0.0.1", &h);
        assert!(p.proxied && !p.direct_local && !p.direct_no_proxy && !p.trusted_local);
        assert_eq!((p.remote_ip.as_str(), p.via), ("100.64.0.7", "tailscale"));
        assert_eq!(p.rate_key(true), "fwd:100.64.0.7");
        // The relay bridge's headers.
        let h = headers(&[
            ("host", "pc.example.com"),
            ("x-forwarded-for", "203.0.113.9"),
            ("x-termpocket-via", "Relay"),
        ]);
        let p = PeerInfo::classify("127.0.0.1", &h);
        assert_eq!((p.remote_ip.as_str(), p.via), ("203.0.113.9", "relay"));
        // A proxy header from a LAN peer counts for nothing.
        let h = headers(&[("host", "my-pc.ts.net"), ("x-forwarded-for", "9.9.9.9")]);
        let p = PeerInfo::classify("192.168.1.5", &h);
        assert!(!p.proxied && !p.loopback);
        assert_eq!((p.remote_ip.as_str(), p.via), ("192.168.1.5", "tailscale"));
        assert_eq!(p.rate_key(true), "192.168.1.5");
        // An empty X-Forwarded-For still marks the request proxied, without a hop.
        let p = PeerInfo::classify("127.0.0.1", &headers(&[("x-forwarded-for", " ")]));
        assert!(p.proxied);
        assert_eq!(p.rate_key(false), "fwd:127.0.0.1");
        let p = PeerInfo::classify("", &HeaderMap::new());
        assert_eq!(p.remote_ip, "unknown");
        assert_eq!(p.rate_key(false), "unknown");
    }

    #[test]
    fn headers_as_node_reads_them() {
        let xff = "x-forwarded-for";
        let h = headers(&[(xff, "1.1.1.1"), (xff, "2.2.2.2")]);
        let got = node_header(&h, xff);
        assert_eq!(got.as_deref(), Some("1.1.1.1, 2.2.2.2"));
        let h = headers(&[("host", "a"), ("host", "b")]);
        assert_eq!(node_header(&h, "host").as_deref(), Some("a"));
        let mut h = HeaderMap::new();
        let cafe = HeaderValue::from_bytes(b"http://caf\xe9").unwrap();
        h.insert("origin", cafe);
        let got = node_header(&h, "origin");
        assert_eq!(got.as_deref(), Some("http://caf\u{e9}"));
        assert_eq!(node_header(&h, "referer"), None);
    }

    /// agent/test/vectors/host-policy.json `peers` (m67 §11.2; shared with core.test.mjs).
    #[test]
    fn the_shared_peer_vectors() {
        let text = include_str!("../../../agent/test/vectors/host-policy.json");
        let doc: serde_json::Value = serde_json::from_str(text).unwrap();
        for c in doc["cases"]["peers"].as_array().unwrap() {
            let mut h = HeaderMap::new();
            for (k, v) in c["headers"].as_object().unwrap() {
                let name = http::HeaderName::from_bytes(k.as_bytes()).unwrap();
                h.append(name, HeaderValue::from_str(v.as_str().unwrap()).unwrap());
            }
            let p = PeerInfo::classify(c["peer"].as_str().unwrap(), &h);
            let vscode = c["kind"] == "vscode";
            assert_eq!(p.rate_key(vscode), c["rateLimitKey"], "{c}");
            assert_eq!(p.remote_ip, c["remoteIp"], "{c}");
            assert_eq!(p.direct_no_proxy, c["directLoopbackNoProxy"], "{c}");
            assert_eq!(p.via, c["via"], "{c}");
        }
    }
}
