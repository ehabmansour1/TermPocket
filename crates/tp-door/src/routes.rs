//! Where this PC can be reached (m67 §6.16; index.js:216-225, 360-392): the relay, Tailscale and
//! the user's `publicUrl` as `routes` (auth result, pairing), the pairing link's base, the LAN
//! addresses of a wildcard bind, and the runtime `publicUrl` (Host policy, self-test).

use std::sync::Mutex;

use serde_json::{json, Value};

use crate::relaycfg::http_origin;
use crate::util::lock;

#[derive(Default)]
struct St {
    /// The http(s) origin of relay.json's url while a relay client runs.
    relay: Option<String>,
    /// The relay is 1.1+ (`multi`), as it said in its hello/state (`None`: not known yet).
    relay_multi: Option<bool>,
    tailscale: Option<String>,
    port: u16,
}

/// The routes, updated by the door as the relay and Tailscale come and go.
pub(crate) struct Routes {
    /// The user's `publicUrl` (config.json or `TERMPOCKET_PUBLIC_URL`).
    user_public: Option<String>,
    /// The bind host (`0.0.0.0`/`::` → LAN URLs).
    host: String,
    st: Mutex<St>,
}

/// http://<loopback>:<port> for a bind host (a wildcard bind is reached through 127.0.0.1;
/// IPv6 bracketed).
pub(crate) fn loopback_url(bind_host: &str, port: u16) -> String {
    let mut host = match bind_host {
        "" | "0.0.0.0" | "::" => "127.0.0.1".to_string(),
        h => h.to_string(),
    };
    if host.contains(':') && !host.starts_with('[') {
        host = format!("[{host}]");
    }
    format!("http://{host}:{port}")
}

/// A Tailscale address (100.64.0.0/10), as index.js tests it.
fn is_tailscale_ip(ip: &str) -> bool {
    let mut parts = ip.split('.');
    let (Some(a), Some(b)) = (parts.next(), parts.next()) else {
        return false;
    };
    a == "100" && b.parse::<u8>().is_ok_and(|b| (64..=127).contains(&b))
}

impl Routes {
    pub(crate) fn new(user_public: Option<String>, host: &str, port: u16) -> Routes {
        let st = St {
            port,
            ..St::default()
        };
        Routes {
            user_public,
            host: host.to_string(),
            st: Mutex::new(st),
        }
    }

    /// The bound port (after listen).
    pub(crate) fn set_port(&self, port: u16) {
        lock(&self.st).port = port;
    }

    pub(crate) fn port(&self) -> u16 {
        lock(&self.st).port
    }

    /// relay.json's url while a client runs for it (`None`: no relay); `multi` is unknown again.
    pub(crate) fn set_relay(&self, url: Option<&str>) {
        let mut st = lock(&self.st);
        st.relay = url.and_then(http_origin);
        st.relay_multi = None;
    }

    /// What the relay said about itself (`multi` in its state info).
    pub(crate) fn set_relay_multi(&self, multi: Option<bool>) {
        lock(&self.st).relay_multi = multi;
    }

    pub(crate) fn set_tailscale(&self, url: Option<String>) {
        lock(&self.st).tailscale = url;
    }

    #[allow(dead_code)] // kept next to the setter; the door keeps its own copy for the line
    pub(crate) fn tailscale(&self) -> Option<String> {
        lock(&self.st).tailscale.clone()
    }

    /// `[{kind:"relay"|"tailscale"|"manual", url}]`: origins, in that order, each once.
    pub(crate) fn list(&self) -> Vec<Value> {
        let (relay, tailscale) = {
            let st = lock(&self.st);
            (st.relay.clone(), st.tailscale.clone())
        };
        let mut out = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        let candidates = [
            ("relay", relay),
            ("tailscale", tailscale),
            ("manual", self.user_public.clone()),
        ];
        for (kind, url) in candidates {
            let Some(origin) = url.as_deref().and_then(http_origin) else {
                continue;
            };
            if seen.contains(&origin) {
                continue;
            }
            out.push(json!({"kind": kind, "url": origin}));
            seen.push(origin);
        }
        out
    }

    /// The pairing QR link's base: the relay when it is 1.1+ (it serves a PWA that understands
    /// `#pair=`), else Tailscale, else the user's `publicUrl`.
    pub(crate) fn link_base(&self) -> Option<String> {
        let st = lock(&self.st);
        if st.relay.is_some() && st.relay_multi == Some(true) {
            return st.relay.clone();
        }
        let base = st.tailscale.clone().or_else(|| self.user_public.clone())?;
        let trimmed = base.trim_end_matches('/');
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    /// relay.json names a relay older than 1.1 (the pairing page says so).
    pub(crate) fn relay_old(&self) -> bool {
        let st = lock(&self.st);
        st.relay.is_some() && st.relay_multi == Some(false)
    }

    /// `http://<LAN address>:<port>` when the door listens on every interface.
    pub(crate) fn lan_urls(&self, ips: &[String]) -> Vec<String> {
        if self.host != "0.0.0.0" && self.host != "::" {
            return Vec::new();
        }
        let port = self.port();
        ips.iter()
            .filter(|ip| !is_tailscale_ip(ip))
            .map(|ip| format!("http://{ip}:{port}"))
            .collect()
    }

    /// The door listens on every interface (the LAN addresses are worth reading).
    pub(crate) fn wildcard(&self) -> bool {
        self.host == "0.0.0.0" || self.host == "::"
    }

    /// The runtime `publicUrl`: the user's, else the relay origin, else Tailscale.
    pub(crate) fn public_url(&self) -> Option<String> {
        if let Some(u) = &self.user_public {
            return Some(u.clone());
        }
        let st = lock(&self.st);
        st.relay.clone().or_else(|| st.tailscale.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_in_order_and_once() {
        let r = Routes::new(
            Some("https://pc.example.com/x".to_string()),
            "127.0.0.1",
            8765,
        );
        assert_eq!(r.link_base().as_deref(), Some("https://pc.example.com/x"));
        assert_eq!(r.public_url().as_deref(), Some("https://pc.example.com/x"));
        r.set_relay(Some("wss://pc.example.com/"));
        r.set_tailscale(Some("https://pc.tail1.ts.net".to_string()));
        let list = r.list();
        assert_eq!(
            list,
            [
                json!({"kind": "relay", "url": "https://pc.example.com"}),
                json!({"kind": "tailscale", "url": "https://pc.tail1.ts.net"}),
            ]
        );
        assert_eq!(r.link_base().as_deref(), Some("https://pc.tail1.ts.net"));
        assert!(!r.relay_old());
        r.set_relay_multi(Some(true));
        assert_eq!(r.link_base().as_deref(), Some("https://pc.example.com"));
        r.set_relay_multi(Some(false));
        assert!(r.relay_old());
        r.set_relay(None);
        assert!(!r.relay_old());
        assert!(r.lan_urls(&["192.168.1.2".to_string()]).is_empty());
    }

    #[test]
    fn lan_and_loopback() {
        let r = Routes::new(None, "0.0.0.0", 0);
        r.set_port(9000);
        let ips = ["100.100.1.1".to_string(), "192.168.1.2".to_string()];
        assert_eq!(r.lan_urls(&ips), ["http://192.168.1.2:9000"]);
        assert_eq!(r.public_url(), None);
        r.set_relay(Some("ws://relay.example.com:8080/x"));
        assert_eq!(
            r.public_url().as_deref(),
            Some("http://relay.example.com:8080")
        );
        assert_eq!(loopback_url("0.0.0.0", 1), "http://127.0.0.1:1");
        assert_eq!(loopback_url("::", 1), "http://127.0.0.1:1");
        assert_eq!(loopback_url("::1", 2), "http://[::1]:2");
        assert_eq!(loopback_url("localhost", 3), "http://localhost:3");
        assert!(is_tailscale_ip("100.127.0.1") && !is_tailscale_ip("100.128.0.1"));
    }
}
