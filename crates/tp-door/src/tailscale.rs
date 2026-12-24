//! Tailscale detection (m67 §6.16; index.js:155-204): when `tailscale serve` already proxies to
//! the door's port, its https URL is a route to this PC (pairing link, `routes`, the self-test).
//! Best effort: each candidate gets 4 s, no window.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use regex::Regex;
use serde_json::Value;

/// Each `tailscale serve status --json` gets this long.
const EXEC_TIMEOUT: Duration = Duration::from_secs(4);

/// `tailscale` on PATH, else the installer's default places (an app started before Tailscale was
/// installed, or by launchd, has a PATH without it).
fn candidates() -> Vec<PathBuf> {
    let mut out = vec![PathBuf::from("tailscale")];
    if cfg!(windows) {
        for var in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(base) = std::env::var_os(var).filter(|b| !b.is_empty()) {
                out.push(PathBuf::from(base).join("Tailscale").join("tailscale.exe"));
            }
        }
    } else if cfg!(target_os = "macos") {
        let mac = [
            "/opt/homebrew/bin/tailscale",
            "/usr/local/bin/tailscale",
            "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        ];
        out.extend(mac.iter().map(PathBuf::from));
    }
    out
}

/// JavaScript truthiness of a parsed JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// index.js `execJson`: the parsed stdout of a successful run, else `None`.
async fn exec_json(file: &Path, args: &[&str]) -> Option<Value> {
    let mut cmd = tokio::process::Command::new(file);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW
        cmd.creation_flags(0x0800_0000);
    }
    let out = tokio::time::timeout(EXEC_TIMEOUT, cmd.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

/// The https URL of the first `Web` handler that proxies to `port` on this PC.
pub(crate) fn url_from_status(status: &Value, port: u16) -> Option<String> {
    let web = status.get("Web")?.as_object()?;
    let re = Regex::new(&format!(r"(127\.0\.0\.1|localhost):{port}/?$")).ok()?;
    for (host_port, cfg) in web {
        let Some(handlers) = cfg.get("Handlers").and_then(Value::as_object) else {
            continue;
        };
        for h in handlers.values() {
            let proxy = h.get("Proxy").and_then(Value::as_str).unwrap_or_default();
            if re.is_match(proxy) {
                let mut parts = host_port.split(':');
                let host = parts.next().unwrap_or_default();
                return Some(
                    match parts.next().filter(|p| !p.is_empty() && *p != "443") {
                        Some(p) => format!("https://{host}:{p}"),
                        None => format!("https://{host}"),
                    },
                );
            }
        }
    }
    None
}

/// index.js `detectTailscaleUrl(port)`.
pub(crate) async fn detect(port: u16) -> Option<String> {
    let mut status = None;
    for file in candidates() {
        if file.as_os_str() != "tailscale" && !file.exists() {
            continue;
        }
        if let Some(v) = exec_json(&file, &["serve", "status", "--json"]).await {
            if truthy(&v) {
                status = Some(v);
                break;
            }
        }
    }
    url_from_status(&status?, port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_handler_for_our_port() {
        let status = json!({"Web": {
            "pc.tail1234.ts.net:443": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:9999"}}},
            "pc.tail1234.ts.net:8443": {"Handlers": {"/": {"Proxy": "http://localhost:8765/"}}},
        }});
        let url = url_from_status(&status, 8765);
        assert_eq!(url.as_deref(), Some("https://pc.tail1234.ts.net:8443"));
        let url = url_from_status(&status, 9999);
        assert_eq!(url.as_deref(), Some("https://pc.tail1234.ts.net"));
        assert_eq!(url_from_status(&status, 876), None);
        assert_eq!(url_from_status(&json!({"Web": null}), 8765), None);
        assert_eq!(url_from_status(&json!([]), 8765), None);
        assert!(!truthy(&json!(0)) && truthy(&json!({})) && !truthy(&json!("")));
    }
}
