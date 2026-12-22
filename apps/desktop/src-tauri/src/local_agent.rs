//! The TermPocket agent on this computer.
//!
//! Its URL and pairing token come from the agent's own config.json (agent/src/config.js), so the
//! launcher can offer "This PC" without pairing.

use std::ffi::OsString;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

/// The agent's default port (DEFAULTS.port in agent/src/config.js).
const DEFAULT_PORT: u16 = 8765;
/// The agent's folder under the config directory.
const DIR_NAME: &str = "TermPocket";
/// The agent's shortest acceptable token (config.js regenerates anything shorter).
const MIN_TOKEN: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalAgent {
    pub url: String,
    pub token: String,
}

/// The local agent's `{url, token}`, or None.
///
/// None when there is no agent config or it is unreadable. `home` is the user's home folder,
/// `config` the platform config folder.
pub fn find(home: Option<PathBuf>, config: Option<PathBuf>) -> Option<LocalAgent> {
    let files = candidates(&env_var, home, config);
    files.into_iter().find_map(|file| read_config(&file))
}

fn env_var(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

/// Where config.json may be, in order.
///
/// Mirrors getConfigDir() in agent/src/config.js: TERMPOCKET_HOME (or the pre-rename
/// VSCONTROL_HOME) replaces the folder outright. Otherwise: %APPDATA%\TermPocket, then the
/// platform config folder (macOS ~/Library/Application Support, Linux $XDG_CONFIG_HOME or
/// ~/.config), then ~/AppData/Roaming/TermPocket (the agent's fallback when APPDATA is unset,
/// which is what it uses on macOS and Linux today).
fn candidates(
    env: &dyn Fn(&str) -> Option<OsString>,
    home: Option<PathBuf>,
    config: Option<PathBuf>,
) -> Vec<PathBuf> {
    let home_var = env("TERMPOCKET_HOME");
    let home_var = home_var.or_else(|| env("VSCONTROL_HOME"));
    if let Some(dir) = home_var.filter(|d| !d.is_empty()) {
        return vec![PathBuf::from(dir).join("config.json")];
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(appdata) = env("APPDATA").filter(|d| !d.is_empty()) {
        dirs.push(PathBuf::from(appdata));
    }
    dirs.extend(config);
    dirs.extend(home.map(|h| h.join("AppData").join("Roaming")));
    let mut files: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        let file = dir.join(DIR_NAME).join("config.json");
        if !files.contains(&file) {
            files.push(file);
        }
    }
    files
}

fn read_config(file: &Path) -> Option<LocalAgent> {
    let text = fs::read_to_string(file).ok()?;
    parse_config(&text)
}

/// The agent's URL and token from config.json text; None when it is not a usable config.
fn parse_config(text: &str) -> Option<LocalAgent> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let config: Value = serde_json::from_str(text).ok()?;
    let token = config.get("token")?.as_str()?;
    if token.len() < MIN_TOKEN {
        return None;
    }
    // The agent takes Number(config.port), so a numeric string works too.
    let port = match config.get("port") {
        None => u64::from(DEFAULT_PORT),
        Some(Value::Number(n)) => n.as_u64()?,
        Some(Value::String(s)) => s.trim().parse().ok()?,
        Some(_) => return None,
    };
    // Port 0 means "any free port": nothing to connect to from here.
    let port = u16::try_from(port).ok().filter(|p| *p != 0)?;
    let host = connect_host(config.get("host").and_then(Value::as_str));
    Some(LocalAgent {
        url: format!("http://{host}:{port}"),
        token: token.to_string(),
    })
}

/// Where to reach the agent: 127.0.0.1 unless config.host is one specific address.
///
/// An agent bound to a Tailscale or LAN IP (`"host": "100.x.y.z"`) or to `::1` does not answer on
/// 127.0.0.1. Wildcards (0.0.0.0, ::) and names (localhost, ...) mean loopback works.
fn connect_host(host: Option<&str>) -> String {
    let bare = host.unwrap_or("").trim();
    let bare = bare.trim_start_matches('[').trim_end_matches(']');
    match bare.parse::<IpAddr>() {
        Ok(ip) if ip.is_unspecified() => "127.0.0.1".to_string(),
        Ok(IpAddr::V4(v4)) => v4.to_string(),
        Ok(IpAddr::V6(v6)) => format!("[{v6}]"),
        Err(_) => "127.0.0.1".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdefXYZ";

    fn no_env(_: &str) -> Option<OsString> {
        None
    }

    fn old_home_env(name: &str) -> Option<OsString> {
        if name == "VSCONTROL_HOME" {
            Some(OsString::from("/data/tp"))
        } else {
            None
        }
    }

    fn appdata_env(name: &str) -> Option<OsString> {
        if name == "APPDATA" {
            Some(OsString::from("/home/me/AppData/Roaming"))
        } else {
            None
        }
    }

    fn in_dir(dir: &Path) -> PathBuf {
        dir.join(DIR_NAME).join("config.json")
    }

    #[test]
    fn reads_agent_config() {
        let text = format!("\u{feff}{{\"port\": 9000, \"token\": \"{TOKEN}\"}}");
        let agent = parse_config(&text).unwrap();
        assert_eq!(agent.url, "http://127.0.0.1:9000");
        assert_eq!(agent.token, TOKEN);

        let text = format!("{{\"token\": \"{TOKEN}\", \"host\": \"0.0.0.0\"}}");
        let agent = parse_config(&text).unwrap();
        assert_eq!(agent.url, "http://127.0.0.1:8765");

        let text = format!("{{\"port\": \" 8800\", \"token\": \"{TOKEN}\"}}");
        let agent = parse_config(&text).unwrap();
        assert_eq!(agent.url, "http://127.0.0.1:8800");

        // An agent bound to one address is reached there.
        let text = format!("{{\"token\": \"{TOKEN}\", \"host\": \"100.64.0.7\"}}");
        let agent = parse_config(&text).unwrap();
        assert_eq!(agent.url, "http://100.64.0.7:8765");
    }

    #[test]
    fn picks_the_address_to_connect_to() {
        let cases = [
            (None, "127.0.0.1"),
            (Some("127.0.0.1"), "127.0.0.1"),
            (Some("0.0.0.0"), "127.0.0.1"),
            (Some("::"), "127.0.0.1"),
            (Some("localhost"), "127.0.0.1"),
            (Some("mypc"), "127.0.0.1"),
            (Some("::1"), "[::1]"),
            (Some("[::1]"), "[::1]"),
            (Some(" 192.168.1.20 "), "192.168.1.20"),
        ];
        for (host, want) in cases {
            assert_eq!(connect_host(host), want, "{host:?}");
        }
    }

    #[test]
    fn ignores_unusable_config() {
        let bad = [
            String::new(),
            "not json".to_string(),
            "[]".to_string(),
            "{\"token\": 5}".to_string(),
            "{\"port\": 8765, \"token\": \"short\"}".to_string(),
            format!("{{\"port\": 0, \"token\": \"{TOKEN}\"}}"),
            format!("{{\"port\": 70000, \"token\": \"{TOKEN}\"}}"),
            format!("{{\"port\": -1, \"token\": \"{TOKEN}\"}}"),
            format!("{{\"port\": null, \"token\": \"{TOKEN}\"}}"),
        ];
        for text in &bad {
            assert_eq!(parse_config(text), None, "{text}");
        }
    }

    #[test]
    fn missing_file_is_none() {
        let file = std::env::temp_dir().join("termpocket-desktop-no-such-dir");
        assert_eq!(read_config(&file.join("config.json")), None);
    }

    #[test]
    fn config_locations_follow_the_agent() {
        let home = PathBuf::from("/home/me");
        let config = home.join(".config");
        let roaming = home.join("AppData").join("Roaming");

        let files = candidates(&no_env, Some(home.clone()), Some(config.clone()));
        assert_eq!(files, vec![in_dir(&config), in_dir(&roaming)]);

        // %APPDATA% first; a folder found twice is listed once.
        let files = candidates(&appdata_env, Some(home.clone()), Some(config.clone()));
        assert_eq!(files, vec![in_dir(&roaming), in_dir(&config)]);

        let files = candidates(&old_home_env, Some(home), Some(config));
        assert_eq!(files, vec![Path::new("/data/tp").join("config.json")]);
    }
}
