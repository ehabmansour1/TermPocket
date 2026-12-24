//! `relay.share`, `relay.set`, `relay.makeDefault` (m67 §4.5): a port of relayAdmin.js. The door
//! answers them while it runs the relay part; [`RelayHost`] is the door's side (relay.json in use,
//! restart, make-default).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::watch;

use crate::devices::Devices;
use crate::door::{Caller, DoorError, Reply};
use crate::log::Log;
use crate::relaycfg::{self, RelayCfg};
use crate::util::js_slice;

/// relay.set waits this long for the probe and for the restarted client's first state.
const WAIT_STATE: Duration = Duration::from_secs(5);

/// The first `connected`/`error` state of a restarted client: `(state, detail)`.
pub(crate) type FirstState = watch::Receiver<Option<(String, Option<String>)>>;

/// What relay admin needs from the door.
pub(crate) trait RelayHost: Send + Sync {
    /// Where relay.json lives (`None`: no config folder).
    fn config_dir(&self) -> Option<PathBuf>;
    /// The relay.json the client runs with (`getRelay`), if any.
    fn current(&self) -> Option<RelayCfg>;
    /// Restarts the client with `cfg`, or stops it (`None`, which emits `off`). The receiver gets
    /// the new client's first `connected`/`error` state.
    fn restart(&self, cfg: Option<RelayCfg>) -> Option<FirstState>;
    /// Sends `{t:"make-default"}`; false when not connected.
    fn make_default(&self) -> bool;
    /// The HTTPS client for the `/healthz` probe.
    fn http(&self) -> Result<reqwest::Client, String>;
    /// The `relay`-scoped logger.
    fn log(&self) -> Log;
    /// M7: the device store (the door keeps devices.json); `None` in M6, where Node keeps it and
    /// records the share itself.
    fn devices(&self) -> Option<Arc<Devices>> {
        None
    }
    /// M7: `devices.changed` to this PC's windows (a share changes `relayKeyShared`).
    fn devices_changed(&self) {}
}

fn coded(code: &'static str, message: impl Into<String>) -> DoorError {
    DoorError {
        code: Some(code),
        message: message.into(),
        data: None,
    }
}

fn forbidden() -> DoorError {
    coded("E_FORBIDDEN", "only TermPocket on this PC can do that")
}

fn bad_param(name: &str) -> DoorError {
    coded(
        "E_BADPARAM",
        format!("missing or invalid parameter: {name}"),
    )
}

/// `^d_[0-9A-HJKMNP-TV-Z]{26}$` (a paired device's id).
pub(crate) fn device_id_ok(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("d_") else {
        return false;
    };
    let crockford = |b: u8| b.is_ascii_digit() || (b.is_ascii_uppercase() && !b"ILOU".contains(&b));
    rest.len() == 26 && rest.bytes().all(crockford)
}

/// The methods answered here.
pub(crate) const METHODS: [&str; 3] = ["relay.share", "relay.set", "relay.makeDefault"];

/// `relay.*` for a caller; `None` for a method that is not relay admin's.
pub(crate) async fn call(host: &dyn RelayHost, m: &str, p: &Value, c: &Caller) -> Option<Reply> {
    if !METHODS.contains(&m) {
        return None;
    }
    let reply = match m {
        "relay.share" => share(host, c),
        "relay.set" => set(host, p, c).await,
        "relay.makeDefault" => make_default(host, c),
        _ => return None,
    };
    Some(reply)
}

fn share(host: &dyn RelayHost, c: &Caller) -> Reply {
    let device = !c.local;
    let store = host.devices();
    // M7: the kind stored when the device paired (devices.json), as relayAdmin.js reads it.
    let kind = match &store {
        Some(store) => store.kind_of(&c.device_id).unwrap_or_default(),
        None => c.kind.clone(),
    };
    if device && !(device_id_ok(&c.device_id) && kind == "computer") {
        // Phones, browsers and master-token sockets never get the key.
        return Err(forbidden());
    }
    let Some(relay) = host.current() else {
        return Err(coded("E_RELAY", "this PC does not use a relay"));
    };
    let log = host.log();
    if device {
        let stored = store.as_ref().and_then(|s| s.name_of(&c.device_id));
        if let Some(store) = &store {
            store.mark_relay_shared(&c.device_id);
            host.devices_changed();
        }
        let name = match &stored {
            Some(n) => n.as_str(),
            None if c.device.is_empty() => c.device_id.as_str(),
            None => c.device.as_str(),
        };
        log.info(&format!("relay key shared with {name}"));
    } else {
        log.info("relay key shared with this PC");
    }
    Ok(json!({"url": relay.url, "key": relay.key}))
}

fn make_default(host: &dyn RelayHost, c: &Caller) -> Reply {
    if !c.local {
        return Err(forbidden());
    }
    if host.current().is_none() {
        return Err(coded("E_RELAY", "this PC does not use a relay"));
    }
    host.make_default();
    host.log()
        .info("asked the relay to open old phone links on this PC");
    Ok(json!({"sent": true}))
}

/// Waits up to 5 s for the first `connected`/`error` state (relayAdmin.js `settle`).
async fn settle(first: Option<FirstState>) -> Option<(String, Option<String>)> {
    let mut rx = first?;
    // Bound to a local, not matched as a tail-expression temporary: the result holds a `Ref`
    // that borrows `rx`, which would otherwise be dropped first (E0597 in edition 2021).
    let got = tokio::time::timeout(WAIT_STATE, rx.wait_for(Option::is_some)).await;
    match got {
        Ok(Ok(state)) => state.clone(),
        _ => None,
    }
}

/// The relay in use has this (normalized) url.
fn same_url(current: &str, url: &str) -> bool {
    relaycfg::normalize_url(&Value::from(current)).as_deref() == Some(url)
}

/// relay.json on disk: `Some(app)`, `Some(false)` for a damaged file, `None` without one.
fn current_file(dir: &std::path::Path) -> Option<bool> {
    match relaycfg::load(dir) {
        Ok(Some(cfg)) => Some(cfg.app),
        Ok(None) => None,
        Err(_) => Some(false),
    }
}

async fn set(host: &dyn RelayHost, p: &Value, c: &Caller) -> Reply {
    if !c.local {
        return Err(forbidden());
    }
    let Some(dir) = host.config_dir() else {
        return Err(coded("E_RELAY", "this PC has no config folder"));
    };
    let log = host.log();
    if p.get("url") == Some(&Value::Null) {
        let Some(app) = current_file(&dir) else {
            settle(host.restart(None)).await;
            return Ok(json!({"url": null}));
        };
        if !app {
            let e = "relay.json was set up by hand: edit or remove it yourself";
            return Err(coded("E_FORBIDDEN", e));
        }
        relaycfg::remove(&dir).map_err(|e| coded("E_RELAY", e))?;
        settle(host.restart(None)).await;
        log.info("relay removed (relay.json renamed to relay.json.removed)");
        return Ok(json!({"url": null}));
    }
    let url = p
        .get("url")
        .and_then(relaycfg::normalize_url)
        .ok_or_else(|| bad_param("url"))?;
    let key = match p.get("key") {
        None | Some(Value::Null) => {
            let current = host.current();
            current.filter(|r| same_url(&r.url, &url)).map(|r| r.key)
        }
        Some(Value::String(k)) => Some(k.clone()),
        Some(_) => None,
    };
    let key = key
        .filter(|k| relaycfg::valid_key(k))
        .ok_or_else(|| bad_param("key"))?;
    let default = match p.get("default") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(bad_param("default")),
    };
    let client = host
        .http()
        .map_err(|e| coded("E_RELAY", format!("cannot reach the relay at {url}: {e}")))?;
    let health = relaycfg::probe(&client, &url, None, WAIT_STATE)
        .await
        .map_err(|e| {
            let e = if e.is_empty() {
                "no answer".to_string()
            } else {
                e
            };
            coded("E_RELAY", format!("cannot reach the relay at {url}: {e}"))
        })?;
    if !health.multi {
        let v = if health.version.is_empty() {
            "older than 1.1".to_string()
        } else {
            js_slice(&health.version, 32).to_string()
        };
        let e = format!(
            "the relay at {url} is version {v}: update it to 1.1.0 or later before a second PC uses it"
        );
        return Err(coded("E_RELAY_OLD", e));
    }
    relaycfg::write(&dir, &url, &key, default).map_err(|e| coded("E_RELAY", e))?;
    let cfg = relaycfg::load(&dir).map_err(|e| coded("E_RELAY", e))?;
    let state = settle(host.restart(cfg)).await;
    let version = if health.version.is_empty() {
        "?"
    } else {
        health.version.as_str()
    };
    let not_default = if default { "" } else { ", not the default PC" };
    log.info(&format!(
        "relay set to {url} (relay {version}{not_default})"
    ));
    if let Some((state, detail)) = state {
        if state == "error" && detail.unwrap_or_default().contains("HTTP 401") {
            return Err(coded("E_RELAY", "the relay refused the key (HTTP 401)"));
        }
    }
    Ok(json!({"url": url, "version": health.version, "multi": true}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct Host {
        dir: Option<PathBuf>,
        current: Mutex<Option<RelayCfg>>,
        restarts: Mutex<Vec<Option<String>>>,
        lines: Arc<Mutex<Vec<String>>>,
        log: Log,
        first: watch::Sender<Option<(String, Option<String>)>>,
    }

    impl Host {
        fn new(dir: Option<PathBuf>) -> Host {
            let lines = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&lines);
            let sink = move |l: &str| seen.lock().unwrap().push(l.to_string());
            let (first, _) = watch::channel(None);
            Host {
                dir,
                current: Mutex::new(None),
                restarts: Mutex::new(Vec::new()),
                lines,
                log: Log::with_debug(Arc::new(sink), false),
                first,
            }
        }
    }

    impl RelayHost for Host {
        fn config_dir(&self) -> Option<PathBuf> {
            self.dir.clone()
        }
        fn current(&self) -> Option<RelayCfg> {
            self.current.lock().unwrap().clone()
        }
        fn restart(&self, cfg: Option<RelayCfg>) -> Option<FirstState> {
            self.restarts
                .lock()
                .unwrap()
                .push(cfg.as_ref().map(|c| c.url.clone()));
            *self.current.lock().unwrap() = cfg;
            Some(self.first.subscribe())
        }
        fn make_default(&self) -> bool {
            true
        }
        fn http(&self) -> Result<reqwest::Client, String> {
            crate::tls::http_client(&crate::tls::client_config(None)?)
        }
        fn log(&self) -> Log {
            self.log.clone()
        }
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn local() -> Caller {
        Caller {
            local: true,
            ..Caller::default()
        }
    }

    fn temp(name: &str) -> PathBuf {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("tp-door-relayadmin-{name}-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn code(r: &Reply) -> (Option<&'static str>, String) {
        match r {
            Err(e) => (e.code, e.message.clone()),
            Ok(v) => panic!("expected an error, got {v}"),
        }
    }

    #[test]
    fn guards_and_share() {
        rt().block_on(async {
            let host = Host::new(None);
            let phone = Caller {
                device_id: "d_0123456789ABCDEFGHJKMNPQRS".to_string(),
                kind: "phone".to_string(),
                ..Caller::default()
            };
            let text = "only TermPocket on this PC can do that".to_string();
            let forbidden = (Some("E_FORBIDDEN"), text);
            for m in METHODS {
                let r = call(&host, m, &json!({}), &phone).await.unwrap();
                assert_eq!(code(&r), forbidden, "{m}");
            }
            assert!(call(&host, "relay.other", &json!({}), &local())
                .await
                .is_none());
            let r = call(&host, "relay.share", &json!({}), &local())
                .await
                .unwrap();
            assert_eq!(
                code(&r),
                (Some("E_RELAY"), "this PC does not use a relay".to_string())
            );
            let r = call(&host, "relay.set", &json!({"url": null}), &local())
                .await
                .unwrap();
            assert_eq!(
                code(&r),
                (Some("E_RELAY"), "this PC has no config folder".to_string())
            );
            *host.current.lock().unwrap() = Some(RelayCfg {
                url: "wss://pc.example.com".to_string(),
                key: "k".repeat(40),
                may_default: true,
                app: true,
                file: PathBuf::from("relay.json"),
            });
            let pc = Caller {
                kind: "computer".to_string(),
                device: "Office PC".to_string(),
                ..phone.clone()
            };
            let r = call(&host, "relay.share", &json!({}), &pc)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                r,
                json!({"url": "wss://pc.example.com", "key": "k".repeat(40)})
            );
            let r = call(&host, "relay.makeDefault", &json!({}), &local())
                .await
                .unwrap();
            assert_eq!(r.unwrap(), json!({"sent": true}));
            let lines = host.lines.lock().unwrap().clone();
            assert!(lines
                .iter()
                .any(|l| l.ends_with("relay key shared with Office PC")));
            assert!(lines.iter().all(|l| !l.contains(&"k".repeat(40))));
            assert!(device_id_ok("d_0123456789ABCDEFGHJKMNPQRS"));
            assert!(!device_id_ok("d_0123456789ABCDEFGHIJKLMNOP"));
        });
    }

    /// M7: the door keeps devices.json, so the stored kind decides and the share is recorded.
    struct StoreHost {
        host: Host,
        store: Arc<Devices>,
        changed: Mutex<u32>,
    }

    impl RelayHost for StoreHost {
        fn config_dir(&self) -> Option<PathBuf> {
            self.host.config_dir()
        }
        fn current(&self) -> Option<RelayCfg> {
            self.host.current()
        }
        fn restart(&self, cfg: Option<RelayCfg>) -> Option<FirstState> {
            self.host.restart(cfg)
        }
        fn make_default(&self) -> bool {
            true
        }
        fn http(&self) -> Result<reqwest::Client, String> {
            self.host.http()
        }
        fn log(&self) -> Log {
            self.host.log()
        }
        fn devices(&self) -> Option<Arc<Devices>> {
            Some(Arc::clone(&self.store))
        }
        fn devices_changed(&self) {
            *self.changed.lock().unwrap() += 1;
        }
    }

    #[test]
    fn a_share_with_the_store_uses_the_stored_kind() {
        rt().block_on(async {
            let host = Host::new(None);
            let log = host.log.clone();
            let clock = crate::config::Clock::default();
            let store = Devices::new(None, log, clock);
            let (pc, _) = store.mint("Office PC", "computer", "relay").unwrap();
            let (phone, _) = store.mint("Pixel", "phone", "relay").unwrap();
            *host.current.lock().unwrap() = Some(RelayCfg {
                url: "wss://pc.example.com".to_string(),
                key: "k".repeat(40),
                may_default: true,
                app: false,
                file: PathBuf::from("relay.json"),
            });
            let host = StoreHost {
                host,
                store: Arc::clone(&store),
                changed: Mutex::new(0),
            };
            let caller = |id: &Value, kind: &str| Caller {
                device_id: id.as_str().unwrap().to_string(),
                kind: kind.to_string(),
                ..Caller::default()
            };
            // A phone that declares itself a computer is still a phone.
            let (p, liar) = (json!({}), caller(&phone["id"], "computer"));
            let r = call(&host, "relay.share", &p, &liar).await.unwrap();
            assert_eq!(code(&r).0, Some("E_FORBIDDEN"));
            let modest = caller(&pc["id"], "phone");
            let r = call(&host, "relay.share", &p, &modest).await.unwrap();
            assert!(r.is_ok());
            let listed = store.list();
            let row = listed.iter().find(|d| d["id"] == pc["id"]).unwrap();
            assert_eq!(row["relayKeyShared"], true);
            assert_eq!(*host.changed.lock().unwrap(), 1);
            let lines = host.host.lines.lock().unwrap().clone();
            let shared = "relay key shared with Office PC";
            assert!(lines.iter().any(|l| l.ends_with(shared)));
        });
    }

    #[test]
    fn set_validates_and_removes_only_app_files() {
        rt().block_on(async {
            let dir = temp("set");
            let host = Host::new(Some(dir.clone()));
            // url:null without relay.json: stop, {url:null}.
            let r = call(&host, "relay.set", &json!({"url": null}), &local())
                .await
                .unwrap();
            assert_eq!(r.unwrap(), json!({"url": null}));
            // A hand-made file stays.
            let file = dir.join("relay.json");
            let hand = json!({"url": "wss://pc.example.com", "key": "h".repeat(40)}).to_string();
            std::fs::write(&file, &hand).unwrap();
            let r = call(&host, "relay.set", &json!({"url": null}), &local())
                .await
                .unwrap();
            let want = "relay.json was set up by hand: edit or remove it yourself";
            assert_eq!(code(&r), (Some("E_FORBIDDEN"), want.to_string()));
            std::fs::write(&file, "{").unwrap();
            let r = call(&host, "relay.set", &json!({"url": null}), &local())
                .await
                .unwrap();
            assert_eq!(code(&r).0, Some("E_FORBIDDEN"));
            // An app-written one is renamed.
            relaycfg::write(&dir, "wss://pc.example.com", &"a".repeat(40), true).unwrap();
            let r = call(&host, "relay.set", &json!({"url": null}), &local())
                .await
                .unwrap();
            assert_eq!(r.unwrap(), json!({"url": null}));
            assert!(dir.join("relay.json.removed").exists());
            assert!(!file.exists());
            // Parameters.
            let k = "k".repeat(40);
            let cases = [
                (json!({"url": "https://pc.example.com"}), "url"),
                (json!({"url": "wss://pc.example.com/x"}), "url"),
                (json!({}), "url"),
                (json!({"url": "wss://pc.example.com"}), "key"),
                (
                    json!({"url": "wss://pc.example.com", "key": "short"}),
                    "key",
                ),
                (json!({"url": "wss://pc.example.com", "key": 5}), "key"),
                (
                    json!({"url": "wss://pc.example.com", "key": k, "default": "no"}),
                    "default",
                ),
                (
                    json!({"url": "wss://pc.example.com", "key": k, "default": null}),
                    "default",
                ),
            ];
            for (p, name) in cases {
                let r = call(&host, "relay.set", &p, &local()).await.unwrap();
                let want = format!("missing or invalid parameter: {name}");
                assert_eq!(code(&r), (Some("E_BADPARAM"), want), "{p}");
            }
            // Unreachable: E_RELAY with the probe's reason.
            let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = closed.local_addr().unwrap().port();
            drop(closed);
            let p = json!({"url": format!("ws://127.0.0.1:{port}"), "key": "k".repeat(40)});
            let r = call(&host, "relay.set", &p, &local()).await.unwrap();
            let (c, e) = code(&r);
            assert_eq!(c, Some("E_RELAY"));
            let prefix = format!("cannot reach the relay at ws://127.0.0.1:{port}: ");
            assert!(e.starts_with(&prefix), "{e}");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }
}
