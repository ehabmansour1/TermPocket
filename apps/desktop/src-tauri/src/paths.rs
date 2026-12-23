//! Where TermPocket keeps its files.
//!
//! - `config_dir`: the engine's (the Node agent's) config folder: `config.json` with the pairing
//!   token, `relay.json`, `devices.json`, plus the app's `machines.json`. Windows:
//!   `%APPDATA%\TermPocket`, the folder the legacy agent already uses, so a migrated install keeps
//!   its pairing. macOS: `~/Library/Application Support/TermPocket`. `TERMPOCKET_HOME` (or the
//!   pre-rename `VSCONTROL_HOME`) replaces it, like `getConfigDir()` in agent/src/config.js.
//! - `data_dir`: everything that is not configuration: `runtime/` (versioned engine and ptyd
//!   copies), `logs/`, `migration.json`, the terminal host's `ptyd/` and `sessions/`. Windows:
//!   `%LOCALAPPDATA%\TermPocketData`, outside the installer's `$INSTDIR`
//!   (`%LOCALAPPDATA%\TermPocket`), so uninstall and repair never reach it. macOS:
//!   `~/Library/Application Support/TermPocket/data`. `TERMPOCKET_DATA` replaces it (tests,
//!   portable setups).
//!
//! The engine always gets `TERMPOCKET_HOME=<config_dir>`.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The folder name under the platform config folder (shared with the agent).
pub const APP_DIR: &str = "TermPocket";
/// The data folder name under `%LOCALAPPDATA%` on Windows.
pub const WINDOWS_DATA_DIR: &str = "TermPocketData";
/// The M0 app's identifier: its config folder holds the M0 `hosts.json`.
pub const M0_IDENTIFIER: &str = "io.github.ehabmansour1.termpocket.desktop";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub logs_dir: PathBuf,
}

/// Reads one environment variable; tests pass a fake.
pub type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

fn real_env(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

/// A non-empty variable.
fn var(env: Env<'_>, name: &str) -> Option<PathBuf> {
    let value = env(name).filter(|v| !v.is_empty());
    value.map(PathBuf::from)
}

/// A non-empty variable, else `default`.
fn var_or(env: Env<'_>, name: &str, default: PathBuf) -> PathBuf {
    var(env, name).unwrap_or(default)
}

/// `TERMPOCKET_HOME`, else the pre-rename `VSCONTROL_HOME` (the agent's own order).
fn home_override(env: Env<'_>) -> Option<PathBuf> {
    let home = var(env, "TERMPOCKET_HOME");
    home.or_else(|| var(env, "VSCONTROL_HOME"))
}

/// The config folder: the override, else `default`.
fn config_or(env: Env<'_>, default: PathBuf) -> PathBuf {
    home_override(env).unwrap_or(default)
}

impl Paths {
    /// This user's folders on this OS.
    pub fn detect() -> Paths {
        Self::detect_with(&real_env)
    }

    /// [`Paths::detect`] with a given environment.
    pub fn detect_with(env: Env<'_>) -> Paths {
        if cfg!(windows) {
            windows_paths(env)
        } else if cfg!(target_os = "macos") {
            macos_paths(env)
        } else {
            unix_paths(env)
        }
    }

    /// The layout under a given config and data folder.
    pub fn from_dirs(config_dir: PathBuf, data_dir: PathBuf) -> Paths {
        Paths {
            runtime_dir: data_dir.join("runtime"),
            logs_dir: data_dir.join("logs"),
            config_dir,
            data_dir,
        }
    }

    /// Everything under one folder (`<root>/config`, `<root>/data`): tests and fakes.
    pub fn under(root: &Path) -> Paths {
        Self::from_dirs(root.join("config"), root.join("data"))
    }

    /// Creates the folders.
    pub fn ensure(&self) -> io::Result<()> {
        fs::create_dir_all(&self.config_dir)?;
        fs::create_dir_all(&self.data_dir)?;
        fs::create_dir_all(&self.runtime_dir)?;
        fs::create_dir_all(&self.logs_dir)
    }

    /// The engine's `config.json`.
    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.json")
    }

    /// `<data>/sessions`: the terminals termpocket-ptyd keeps (one folder each).
    pub fn sessions_dir(&self) -> PathBuf {
        self.data_dir.join("sessions")
    }

    /// `<data>/ptyd`: termpocket-ptyd's info files, state and policy.
    pub fn ptyd_dir(&self) -> PathBuf {
        self.data_dir.join("ptyd")
    }
}

/// The user's home folder (`USERPROFILE` on Windows, `HOME` elsewhere).
pub fn home_dir(env: Env<'_>) -> Option<PathBuf> {
    if cfg!(windows) {
        let profile = var(env, "USERPROFILE");
        profile.or_else(|| var(env, "HOME"))
    } else {
        var(env, "HOME")
    }
}

fn home_or_dot(env: Env<'_>) -> PathBuf {
    home_dir(env).unwrap_or_else(|| PathBuf::from("."))
}

/// Windows: `%APPDATA%\TermPocket` and `%LOCALAPPDATA%\TermPocketData`.
pub fn windows_paths(env: Env<'_>) -> Paths {
    let home = home_or_dot(env).join("AppData");
    let roaming = var_or(env, "APPDATA", home.join("Roaming"));
    let local = var_or(env, "LOCALAPPDATA", home.join("Local"));
    let config = config_or(env, roaming.join(APP_DIR));
    let data = var_or(env, "TERMPOCKET_DATA", local.join(WINDOWS_DATA_DIR));
    Paths::from_dirs(config, data)
}

/// macOS: both under `~/Library/Application Support/TermPocket`.
pub fn macos_paths(env: Env<'_>) -> Paths {
    let library = home_or_dot(env).join("Library");
    let support = library.join("Application Support").join(APP_DIR);
    let config = config_or(env, support.clone());
    let data = var_or(env, "TERMPOCKET_DATA", support.join("data"));
    Paths::from_dirs(config, data)
}

/// Other Unix systems (not shipped; keeps the crate building there): XDG folders.
pub fn unix_paths(env: Env<'_>) -> Paths {
    let home = home_or_dot(env);
    let config_base = var_or(env, "XDG_CONFIG_HOME", home.join(".config"));
    let data_base = var_or(env, "XDG_DATA_HOME", home.join(".local/share"));
    let config = config_or(env, config_base.join(APP_DIR));
    let data = var_or(env, "TERMPOCKET_DATA", data_base.join("TermPocketData"));
    Paths::from_dirs(config, data)
}

/// The M0 app's config folder (Tauri's `app_config_dir` for the old identifier).
pub fn m0_config_dir() -> Option<PathBuf> {
    m0_config_dir_with(&real_env)
}

/// [`m0_config_dir`] with a given environment.
pub fn m0_config_dir_with(env: Env<'_>) -> Option<PathBuf> {
    let home = home_or_dot(env);
    let base = if cfg!(windows) {
        var_or(env, "APPDATA", home.join("AppData").join("Roaming"))
    } else if cfg!(target_os = "macos") {
        home.join("Library").join("Application Support")
    } else {
        var_or(env, "XDG_CONFIG_HOME", home.join(".config"))
    };
    Some(base.join(M0_IDENTIFIER))
}

#[cfg(test)]
mod tests {
    use super::*;

    type Pairs = &'static [(&'static str, &'static str)];

    fn env_of(pairs: Pairs) -> impl Fn(&str) -> Option<OsString> {
        move |name| {
            let found = pairs.iter().find(|(k, _)| *k == name);
            found.map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn windows_layout() {
        let env = env_of(&[
            ("USERPROFILE", "C:/Users/me"),
            ("APPDATA", "C:/Users/me/AppData/Roaming"),
            ("LOCALAPPDATA", "C:/Users/me/AppData/Local"),
        ]);
        let p = windows_paths(&env);
        let roaming = Path::new("C:/Users/me/AppData/Roaming");
        assert_eq!(p.config_dir, roaming.join("TermPocket"));
        let local = Path::new("C:/Users/me/AppData/Local");
        let data = local.join("TermPocketData");
        assert_eq!(p.data_dir, data);
        assert_eq!(p.runtime_dir, data.join("runtime"));
        assert_eq!(p.logs_dir, data.join("logs"));
        assert_eq!(p.config_file(), p.config_dir.join("config.json"));
        assert_eq!(p.sessions_dir(), data.join("sessions"));
        assert_eq!(p.ptyd_dir(), data.join("ptyd"));
    }

    #[test]
    fn windows_overrides_and_fallbacks() {
        let env = env_of(&[
            ("USERPROFILE", "C:/Users/me"),
            ("TERMPOCKET_HOME", "D:/tp"),
            ("TERMPOCKET_DATA", "D:/tpdata"),
        ]);
        let p = windows_paths(&env);
        assert_eq!(p.config_dir, PathBuf::from("D:/tp"));
        assert_eq!(p.data_dir, PathBuf::from("D:/tpdata"));

        // Pre-rename variable, no APPDATA / LOCALAPPDATA: derived from the profile.
        // HOME too: home_dir() reads HOME when the tests run on macOS.
        let env = env_of(&[
            ("USERPROFILE", "C:/u"),
            ("HOME", "C:/u"),
            ("VSCONTROL_HOME", "D:/o"),
        ]);
        let p = windows_paths(&env);
        assert_eq!(p.config_dir, PathBuf::from("D:/o"));
        let local = Path::new("C:/u").join("AppData").join("Local");
        assert_eq!(p.data_dir, local.join("TermPocketData"));

        // An empty override is ignored.
        let env = env_of(&[("APPDATA", "C:/r"), ("TERMPOCKET_HOME", "")]);
        let want = Path::new("C:/r").join("TermPocket");
        assert_eq!(windows_paths(&env).config_dir, want);
    }

    #[test]
    fn macos_layout() {
        let env = env_of(&[("HOME", "/Users/me")]);
        let p = macos_paths(&env);
        let library = Path::new("/Users/me").join("Library");
        let support = library.join("Application Support").join("TermPocket");
        assert_eq!(p.config_dir, support);
        assert_eq!(p.data_dir, support.join("data"));
        assert_eq!(p.runtime_dir, support.join("data").join("runtime"));

        let env = env_of(&[("HOME", "/Users/me"), ("TERMPOCKET_HOME", "/t")]);
        let p = macos_paths(&env);
        assert_eq!(p.config_dir, PathBuf::from("/t"));
        assert_eq!(p.data_dir, support.join("data"));
    }

    #[test]
    fn under_one_root() {
        let p = Paths::under(Path::new("/x"));
        assert_eq!(p.config_dir, Path::new("/x").join("config"));
        let data = Path::new("/x").join("data");
        assert_eq!(p.logs_dir, data.join("logs"));
    }

    #[test]
    fn m0_folder() {
        let env = env_of(&[("APPDATA", "C:/r"), ("HOME", "/h")]);
        let dir = m0_config_dir_with(&env).unwrap();
        assert!(dir.ends_with(M0_IDENTIFIER));
        if cfg!(windows) {
            assert_eq!(dir, Path::new("C:/r").join(M0_IDENTIFIER));
        }
        if cfg!(target_os = "macos") {
            let support = Path::new("/h/Library/Application Support");
            assert_eq!(dir, support.join(M0_IDENTIFIER));
        }
    }
}
