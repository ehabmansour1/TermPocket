//! tp-door: the engine (m67), ported from Node to Rust, running in-process in the app host on its
//! own tokio runtime. M6a: the relay client and its data sockets, the Upload/Get transport, relay
//! admin. M6b: the windows helper supervisor and the system, screen and input methods. M7: the
//! front door (HTTP, WebSocket, auth, devices, pairing, monitor); since WP7 Phase C it is the
//! only mode (Node, its door pipe and the Proxy mode are gone).

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

mod demo;
mod door;
mod helper;
#[cfg(windows)]
mod helperjob;
mod input;
mod jsonfile;
mod keys;
mod lines;
mod log;
pub mod opts;
mod params;
mod power;
mod relay;
mod relayadmin;
mod relaycfg;
mod screen;
mod syncnet;
mod syncreq;
mod sysinfo;
mod system;
mod tls;
mod util;

// M7 front door (m67 §6), declared unconditionally: a module whose file is missing fails the
// build with "file not found for module", never silently.
// WP5: transport, auth, dispatch, the bus, the relay bridge.
mod bus;
mod clients;
mod conn;
mod gate;
mod http;
mod limiter;
mod methods;
mod peer;
mod policy;
mod relaybridge;
mod statics;
mod wscodec;
mod wsdeflate;
// WP6: identity, devices, pairing, monitor, VS Code hub, pty facade, orchestration.
mod config;
mod devices;
mod managed;
mod monitor;
mod pairing;
mod pairpage;
mod ptyfacade;
mod routes;
mod selftest;
mod tailscale;
mod vscodehub;

#[cfg(feature = "test-knobs")]
pub use crate::door::Knobs;
pub use crate::door::{start, Door, DoorConfig, LineFn, LogFn};
/// `tp-door --as-fake-helper`: the scripted windows helper of the tests (test-knobs only).
#[cfg(feature = "test-knobs")]
pub use crate::helper::run_fake_helper;

/// The door's log redaction patterns (m67 §3.4: keys, tokens, codes) applied to `text`, for what
/// the host logs outside the door (its panic hook).
pub fn redact(text: &str) -> String {
    crate::log::redact_patterns(text)
}

/// The relay of relay.json as the desktop app's updater uses it: its https origin and the relay
/// key.
#[derive(Clone, PartialEq, Eq)]
pub struct UpdateServer {
    /// `https://host[:port]` (relay.json's `wss://` url as an origin).
    pub origin: String,
    /// The relay key (`Authorization: Bearer <key>`); never logged.
    pub key: String,
}

impl std::fmt::Debug for UpdateServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateServer")
            .field("origin", &self.origin)
            .field("key", &"…")
            .finish()
    }
}

/// relay.json in `config_dir` as an update server: None without relay.json, when it cannot be read,
/// or when its url is not `wss://` (the updater sends the key only over https).
pub fn update_server(config_dir: &std::path::Path) -> Option<UpdateServer> {
    let cfg = relaycfg::load(config_dir).ok().flatten()?;
    let scheme = cfg.url.get(..6)?;
    if !scheme.eq_ignore_ascii_case("wss://") {
        return None;
    }
    let origin = relaycfg::http_origin(&cfg.url)?;
    if !origin.starts_with("https://") {
        return None;
    }
    Some(UpdateServer {
        origin,
        key: cfg.key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_server_reads_relay_json() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("tp-door-update-server-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // No relay.json.
        assert_eq!(update_server(&dir), None);
        let key = "k".repeat(40);
        let file = dir.join("relay.json");
        let secure = format!(r#"{{"url":"wss://pc.example.com/","key":"{key}"}}"#);
        std::fs::write(&file, secure).unwrap();
        let server = update_server(&dir).unwrap();
        assert_eq!(server.origin, "https://pc.example.com");
        assert_eq!(server.key, key);
        let shown = format!("{server:?}");
        assert!(shown.contains("https://pc.example.com"), "{shown}");
        assert!(!shown.contains(&key), "{shown}");
        let port = format!(r#"{{"url":"WSS://pc.example.com:8443","key":"{key}"}}"#);
        std::fs::write(&file, port).unwrap();
        let server = update_server(&dir).unwrap();
        assert_eq!(server.origin, "https://pc.example.com:8443");
        // ws:// (local tests): the key never goes over plain http.
        let plain = format!(r#"{{"url":"ws://127.0.0.1:8080","key":"{key}"}}"#);
        std::fs::write(&file, plain).unwrap();
        assert_eq!(update_server(&dir), None);
        // An invalid relay.json.
        std::fs::write(&file, r#"{"url":"wss://pc.example.com","key":"short"}"#).unwrap();
        assert_eq!(update_server(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
