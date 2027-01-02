//! The desktop updater's decisions (updater.rs), without Tauri so they are unit-tested:
//! `<data>/updates.json` (the user's choices and what the update window already did), which
//! found update to use (the user's server or GitHub), the server's addresses,
//! `<data>/update-attempt.json` (did the last install work?), when "Update by itself" may
//! install, when a relay push asks for a check, and plain words for an updater error.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// `<data>/updates.json`: `{"auto": true, "install": false, "shown": "x.y.z", "failed": "x.y.z"}`.
pub const PREFS_FILE: &str = "updates.json";
/// `<data>/update-attempt.json`: written right before an update installs, read at the next start.
pub const ATTEMPT_FILE: &str = "update-attempt.json";
/// Idle time before "Update by itself" installs (ms).
pub const IDLE_MS: u64 = 120_000;
/// A relay push for a version already acted on is ignored for this long (ms).
const PUSH_AGAIN_MS: u64 = 30 * 60 * 1000;
/// A start this soon after an automatic install began is that install's restart (ms): the
/// installer starts the new version (or the old one again) within seconds.
const QUIET_START_MS: u64 = 5 * 60 * 1000;

const SIGNATURE: &str =
    "The downloaded update is not signed by TermPocket, so it was not installed.";
const DISK: &str = "There is not enough free disk space for the update.";
const NETWORK: &str =
    "TermPocket could not reach the update server. Check the internet connection and try again.";
const NO_UPDATE: &str = "The update server has no update for this computer right now.";

/// The updater's settings and memory (`<data>/updates.json`; every field is optional there).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prefs {
    /// "Check for updates automatically" (Welcome › This PC); also gates the relay's push.
    pub auto: bool,
    /// "Update by itself from now on" (the update window).
    pub install: bool,
    /// The version whose update window opened by itself (it never opens by itself again for it).
    pub shown: Option<String>,
    /// The version whose install did not work: it blocks only automatic installs of that version.
    pub failed: Option<String>,
}

impl Default for Prefs {
    fn default() -> Prefs {
        Prefs {
            auto: true,
            install: false,
            shown: None,
            failed: None,
        }
    }
}

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// The JSON object in `file`, or an empty one (missing, unreadable or not an object).
fn read_object(file: &Path) -> Map<String, Value> {
    let body = fs::read_to_string(file).unwrap_or_default();
    match serde_json::from_str::<Value>(&body) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

fn prefs_of(map: &Map<String, Value>) -> Prefs {
    let flag = |key: &str, def: bool| map.get(key).and_then(Value::as_bool).unwrap_or(def);
    let version = |key: &str| map.get(key).and_then(Value::as_str).map(str::to_string);
    Prefs {
        auto: flag("auto", true),
        install: flag("install", false),
        shown: version("shown"),
        failed: version("failed"),
    }
}

/// Writes `body` to `file` through `<file>.tmp` and a rename.
pub(crate) fn write_atomic(file: &Path, body: &str) -> Result<(), String> {
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir).map_err(text)?;
    }
    let mut name = file.as_os_str().to_owned();
    name.push(".tmp");
    let tmp = std::path::PathBuf::from(name);
    fs::write(&tmp, body).map_err(text)?;
    fs::rename(&tmp, file).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}

/// `<data>/updates.json` (missing or malformed: the defaults).
pub fn read_prefs(data_dir: &Path) -> Prefs {
    prefs_of(&read_object(&data_dir.join(PREFS_FILE)))
}

/// Read-modify-write: keeps unknown keys; writes updates.json.tmp then renames.
pub fn update_prefs(data_dir: &Path, change: impl FnOnce(&mut Prefs)) -> Result<Prefs, String> {
    let file = data_dir.join(PREFS_FILE);
    let mut map = read_object(&file);
    let mut prefs = prefs_of(&map);
    change(&mut prefs);
    map.insert("auto".into(), Value::Bool(prefs.auto));
    map.insert("install".into(), Value::Bool(prefs.install));
    for (key, value) in [("shown", &prefs.shown), ("failed", &prefs.failed)] {
        match value {
            Some(version) => map.insert(key.into(), Value::from(version.as_str())),
            None => map.remove(key),
        };
    }
    let body = serde_json::to_string(&Value::Object(map)).map_err(text)?;
    write_atomic(&file, &format!("{body}\n"))?;
    Ok(prefs)
}

fn parse(version: &str) -> Option<semver::Version> {
    semver::Version::parse(version.trim()).ok()
}

/// Semver precedence: the build metadata is ignored.
fn precedence(v: &semver::Version) -> (u64, u64, u64, &semver::Prerelease) {
    (v.major, v.minor, v.patch, &v.pre)
}

/// Semver: `a` is newer than `b` (false when either is not a version).
pub fn newer(a: &str, b: &str) -> bool {
    match (parse(a), parse(b)) {
        (Some(a), Some(b)) => precedence(&a) > precedence(&b),
        _ => false,
    }
}

/// Where an update was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The user's own relay (relay.json), which mirrors the GitHub releases.
    Server,
    /// The GitHub releases (latest.json on the rolling `desktop-updates` release).
    Github,
}

impl Source {
    /// `"server"` | `"github"` (update_status, the log).
    pub fn name(self) -> &'static str {
        match self {
            Source::Server => "server",
            Source::Github => "github",
        }
    }
}

/// Which found update to use: the newer one; the server on a tie; None when neither.
pub fn pick(server: Option<&str>, github: Option<&str>) -> Option<Source> {
    match (server, github) {
        (Some(s), Some(g)) if newer(g, s) => Some(Source::Github),
        (Some(_), _) => Some(Source::Server),
        (None, Some(_)) => Some(Source::Github),
        (None, None) => None,
    }
}

/// "<origin>/updates/v1/{{target}}/{{arch}}/{{current_version}}"
pub fn server_endpoint(origin: &str) -> String {
    let mut url = origin.trim_end_matches('/').to_string();
    url.push_str("/updates/v1/{{target}}/{{arch}}/{{current_version}}");
    url
}

/// The relay's download address moved onto relay.json's origin: the path of `announced` must be
/// /updates/v1/files/<version>/<file> (two non-empty segments of [A-Za-z0-9._%+-], no "..", no
/// %2F/%5C), with no query and no fragment. Result: origin + path.
pub fn server_download_url(origin: &str, announced: &str) -> Result<String, String> {
    let bad = || "the update server sent a bad download address".to_string();
    let url = url::Url::parse(announced).map_err(|_| bad())?;
    if url.query().is_some() || url.fragment().is_some() {
        return Err(bad());
    }
    let path = url.path();
    let rest = path.strip_prefix("/updates/v1/files/").ok_or_else(bad)?;
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b"._%+-".contains(&b);
    let segment_ok = |s: &&str| {
        let lower = s.to_ascii_lowercase();
        let escaped_slash = lower.contains("%2f") || lower.contains("%5c");
        !s.is_empty() && !s.contains("..") && !escaped_slash && s.bytes().all(allowed)
    };
    let segments: Vec<&str> = rest.split('/').collect();
    if segments.len() != 2 || !segments.iter().all(segment_ok) {
        return Err(bad());
    }
    Ok(format!("{}{path}", origin.trim_end_matches('/')))
}

/// An install that was started (`<data>/update-attempt.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    /// The version being installed.
    pub version: String,
    /// The version that was running.
    pub from: String,
    /// When (ms since the epoch).
    pub at: u64,
    /// Started by "Update by itself" (not by the user).
    pub auto: bool,
}

/// Writes `<data>/update-attempt.json` (right before the install).
pub fn write_attempt(data_dir: &Path, attempt: &Attempt) -> Result<(), String> {
    let body = serde_json::to_string(attempt).map_err(text)?;
    write_atomic(&data_dir.join(ATTEMPT_FILE), &format!("{body}\n"))
}

/// Reads and removes update-attempt.json (None when missing or malformed).
pub fn take_attempt(data_dir: &Path) -> Option<Attempt> {
    let file = data_dir.join(ATTEMPT_FILE);
    let body = fs::read_to_string(&file).ok();
    let _ = fs::remove_file(&file);
    serde_json::from_str(&body?).ok()
}

/// What the last install did, seen from the version that runs now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptResult {
    /// The update (or a newer version) runs: the running version.
    Installed(String),
    /// The version that was running before still runs: the install did not work.
    Failed(Attempt),
    /// Neither (another version was installed in between).
    Stale,
}

/// running ≥ version → Installed; running == from → Failed; otherwise Stale.
pub fn resolve_attempt(attempt: Attempt, running: &str) -> AttemptResult {
    let installed = match (parse(running), parse(&attempt.version)) {
        (Some(r), Some(v)) => precedence(&r) >= precedence(&v),
        _ => false,
    };
    if installed {
        AttemptResult::Installed(running.to_string())
    } else if attempt.from.trim() == running.trim() {
        AttemptResult::Failed(attempt)
    } else {
        AttemptResult::Stale
    }
}

/// This start follows "Update by itself": the attempt was automatic, began less than 5 minutes
/// ago, and this version is its result (installed, or the old version again after a failure).
/// The user may be typing in another app then, so no window opens by itself or takes the focus.
pub fn quiet_start(attempt: &Attempt, running: &str, now_ms: u64) -> bool {
    attempt.auto
        && now_ms.saturating_sub(attempt.at) < QUIET_START_MS
        && resolve_attempt(attempt.clone(), running) != AttemptResult::Stale
}

/// No key or pointer press for [`IDLE_MS`].
pub fn idle_enough(now_ms: u64, last_input_ms: u64) -> bool {
    now_ms.saturating_sub(last_input_ms) >= IDLE_MS
}

/// "Update by itself" may install `version` now.
pub fn may_install_by_itself(prefs: &Prefs, version: &str, idle: bool, busy: bool) -> bool {
    prefs.install && prefs.failed.as_deref() != Some(version) && idle && !busy
}

/// One round of "are your unsaved editors safe?" right before "Update by itself" installs: every
/// editor window backs up its unsaved editors and answers whether they all are (or it has none).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupRound {
    id: u64,
    /// The windows that have not answered yet.
    waiting: Vec<String>,
    /// A window could not back up its unsaved editors.
    refused: bool,
}

impl BackupRound {
    /// Round `id`, asked of the windows labelled `windows`.
    pub fn new(id: u64, windows: Vec<String>) -> BackupRound {
        BackupRound {
            id,
            waiting: windows,
            refused: false,
        }
    }

    /// The round's number: the windows answer with it.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// `window` answered round `id` (`ok`: its unsaved editors are backed up, or it has none). An
    /// answer to another round, a second answer, or one from a window that was not asked changes
    /// nothing.
    pub fn answer(&mut self, id: u64, window: &str, ok: bool) {
        if id != self.id {
            return;
        }
        let before = self.waiting.len();
        self.waiting.retain(|w| w != window);
        if self.waiting.len() < before && !ok {
            self.refused = true;
        }
    }

    /// `Some(true)`: every window's editors are safe; `Some(false)`: a window's are not; `None`: a
    /// window has not answered yet.
    pub fn outcome(&self) -> Option<bool> {
        if self.refused {
            Some(false)
        } else if self.waiting.is_empty() {
            Some(true)
        } else {
            None
        }
    }
}

/// Act on a relay push: auto on, pushed newer than running, not the ready version (nor older than
/// it), and not the same version acted on less than 30 min ago.
pub fn should_check_on_push(
    auto: bool,
    running: &str,
    pushed: &str,
    ready: Option<&str>,
    last: Option<(&str, u64)>,
    now_ms: u64,
) -> bool {
    if !auto || !newer(pushed, running) {
        return false;
    }
    if ready.is_some_and(|r| !newer(pushed, r)) {
        return false;
    }
    match last {
        Some((version, at)) => version != pushed || now_ms.saturating_sub(at) >= PUSH_AGAIN_MS,
        None => true,
    }
}

/// 5–30 s, spread by the clock: 5_000 + now_ms % 25_000.
pub fn push_delay_ms(now_ms: u64) -> u64 {
    5_000 + now_ms % 25_000
}

/// Plain words for an updater error (lower-cased substring match, first hit wins).
pub fn plain_error(raw: &str) -> String {
    let lower = raw.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    if has(&["signature", "minisign", "signed for"]) {
        return SIGNATURE.into();
    }
    let disk = [
        "os error 28",
        "os error 112",
        "no space",
        "not enough space",
    ];
    if has(&disk) {
        return DISK.into();
    }
    let network = [
        "error sending request",
        "dns",
        "connect",
        "timed out",
        "timeout",
        "network",
    ];
    if has(&network) {
        return NETWORK.into();
    }
    if has(&["valid release json", "404"]) {
        return NO_UPDATE.into();
    }
    format!("The update did not work: {raw}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let unique = format!("termpocket-updplan-test-{name}-{}", std::process::id());
        let dir = std::env::temp_dir().join(unique);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn versions_compare_as_semver() {
        assert!(newer("2.4.1", "2.4.0"));
        assert!(newer("2.10.0", "2.9.9"));
        assert!(newer("2.4.0", "2.4.0-preview"));
        assert!(newer("2.4.0-rc.2", "2.4.0-rc.1"));
        assert!(!newer("2.4.0", "2.4.0"));
        assert!(!newer("2.4.0+b2", "2.4.0+b1"), "build metadata is ignored");
        assert!(!newer("2.4.0", "2.4.1"));
        assert!(!newer("x", "2.4.0"));
        assert!(!newer("2.4.1", "x"));
    }

    #[test]
    fn pick_takes_the_newer_and_the_server_on_a_tie() {
        assert_eq!(pick(None, None), None);
        assert_eq!(pick(Some("2.4.1"), None), Some(Source::Server));
        assert_eq!(pick(None, Some("2.4.1")), Some(Source::Github));
        assert_eq!(pick(Some("2.4.2"), Some("2.4.1")), Some(Source::Server));
        assert_eq!(pick(Some("2.4.1"), Some("2.4.2")), Some(Source::Github));
        assert_eq!(pick(Some("2.4.1"), Some("2.4.1")), Some(Source::Server));
        assert_eq!(Source::Server.name(), "server");
        assert_eq!(Source::Github.name(), "github");
    }

    #[test]
    fn server_addresses() {
        let origin = "https://pc.example.com";
        let endpoint = server_endpoint(origin);
        let want = "https://pc.example.com/updates/v1/{{target}}/{{arch}}/{{current_version}}";
        assert_eq!(endpoint, want);
        assert_eq!(server_endpoint("https://pc.example.com/"), want);
        assert!(url::Url::parse(&endpoint).is_ok());
        let file = "/updates/v1/files/2.4.1/TermPocket_2.4.1_x64-setup.exe";
        let good = format!("https://pc.example.com{file}");
        let want = format!("{origin}{file}");
        assert_eq!(server_download_url(origin, &good), Ok(want.clone()));
        // The host the relay named is not trusted: the path moves onto relay.json's origin.
        let foreign = format!("https://other.example.com:8443{file}");
        assert_eq!(server_download_url(origin, &foreign), Ok(want));
        let plus = "https://x.example.com/updates/v1/files/2.4.1%2Bb1/TermPocket.app.tar.gz";
        let moved = server_download_url(origin, plus).unwrap();
        assert_eq!(
            moved,
            "https://pc.example.com/updates/v1/files/2.4.1%2Bb1/TermPocket.app.tar.gz"
        );
        let bad = [
            "https://pc.example.com/updates/v2/files/2.4.1/a.exe",
            "https://pc.example.com/files/2.4.1/a.exe",
            "https://pc.example.com/updates/v1/files/2.4.1/a.exe?x=1",
            "https://pc.example.com/updates/v1/files/2.4.1/a.exe?",
            "https://pc.example.com/updates/v1/files/2.4.1/a.exe#x",
            "https://pc.example.com/updates/v1/files/2.4.1/../a.exe",
            "https://pc.example.com/updates/v1/files/2.4.1/a..exe",
            "https://pc.example.com/updates/v1/files/2.4.1/..%2Fa.exe",
            "https://pc.example.com/updates/v1/files/2.4.1%2fx/a.exe",
            "https://pc.example.com/updates/v1/files/2.4.1/a%5Cb.exe",
            "https://pc.example.com/updates/v1/files/2.4.1/x/a.exe",
            "https://pc.example.com/updates/v1/files/2.4.1/",
            "https://pc.example.com/updates/v1/files/2.4.1",
            "not a url",
        ];
        for announced in bad {
            assert!(
                server_download_url(origin, announced).is_err(),
                "{announced}"
            );
        }
    }

    #[test]
    fn prefs_keep_unknown_keys() {
        let dir = temp_dir("prefs");
        assert_eq!(read_prefs(&dir), Prefs::default());
        assert!(Prefs::default().auto && !Prefs::default().install);
        let file = dir.join(PREFS_FILE);
        fs::write(
            &file,
            r#"{"auto": false, "extra": {"x": 1}, "shown": "2.4.1"}"#,
        )
        .unwrap();
        let prefs = read_prefs(&dir);
        assert!(!prefs.auto);
        assert_eq!(prefs.shown.as_deref(), Some("2.4.1"));
        let after = update_prefs(&dir, |p| p.install = true).unwrap();
        assert!(after.install && !after.auto);
        let saved: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(saved["extra"]["x"], 1);
        assert_eq!(saved["auto"], false);
        assert_eq!(saved["install"], true);
        assert_eq!(saved["shown"], "2.4.1");
        assert!(saved.get("failed").is_none());
        // A field set to None is removed; the others stay.
        update_prefs(&dir, |p| {
            p.shown = None;
            p.failed = Some("2.4.1".into());
        })
        .unwrap();
        let prefs = read_prefs(&dir);
        assert_eq!(prefs.shown, None);
        assert_eq!(prefs.failed.as_deref(), Some("2.4.1"));
        assert!(prefs.install && !prefs.auto);
        assert!(!dir.join("updates.json.tmp").exists());
        // Malformed: the defaults (and a write starts again from them).
        fs::write(&file, "{not json").unwrap();
        assert_eq!(read_prefs(&dir), Prefs::default());
        fs::write(&file, "[1, 2]").unwrap();
        assert_eq!(read_prefs(&dir), Prefs::default());
        let fresh = update_prefs(&dir, |p| p.auto = false).unwrap();
        assert_eq!(
            fresh,
            Prefs {
                auto: false,
                ..Prefs::default()
            }
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn attempts_resolve_at_the_next_start() {
        let dir = temp_dir("attempt");
        assert_eq!(take_attempt(&dir), None);
        let attempt = Attempt {
            version: "2.4.1".into(),
            from: "2.4.0".into(),
            at: 1_798_300_000_000,
            auto: true,
        };
        write_attempt(&dir, &attempt).unwrap();
        let body = fs::read_to_string(dir.join(ATTEMPT_FILE)).unwrap();
        let want = r#"{"version":"2.4.1","from":"2.4.0","at":1798300000000,"auto":true}"#;
        assert_eq!(body.trim_end(), want);
        assert_eq!(take_attempt(&dir), Some(attempt.clone()));
        assert!(!dir.join(ATTEMPT_FILE).exists(), "taken");
        fs::write(dir.join(ATTEMPT_FILE), "nope").unwrap();
        assert_eq!(take_attempt(&dir), None);
        assert!(
            !dir.join(ATTEMPT_FILE).exists(),
            "a malformed file is removed too"
        );

        let installed = resolve_attempt(attempt.clone(), "2.4.1");
        assert_eq!(installed, AttemptResult::Installed("2.4.1".into()));
        let newer_one = resolve_attempt(attempt.clone(), "2.5.0");
        assert_eq!(newer_one, AttemptResult::Installed("2.5.0".into()));
        let failed = resolve_attempt(attempt.clone(), "2.4.0");
        assert_eq!(failed, AttemptResult::Failed(attempt.clone()));
        assert_eq!(resolve_attempt(attempt, "2.3.9"), AttemptResult::Stale);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_by_itself_waits_for_idle() {
        assert!(!idle_enough(1_000_000 + 119_999, 1_000_000));
        assert!(idle_enough(1_000_000 + 120_000, 1_000_000));
        assert!(!idle_enough(5, 10), "a clock that went back is not idle");
        let on = Prefs {
            install: true,
            ..Prefs::default()
        };
        assert!(may_install_by_itself(&on, "2.4.1", true, false));
        assert!(!may_install_by_itself(
            &Prefs::default(),
            "2.4.1",
            true,
            false
        ));
        assert!(!may_install_by_itself(&on, "2.4.1", false, false));
        assert!(!may_install_by_itself(&on, "2.4.1", true, true), "busy");
        let failed = Prefs {
            failed: Some("2.4.1".into()),
            ..on.clone()
        };
        assert!(!may_install_by_itself(&failed, "2.4.1", true, false));
        assert!(may_install_by_itself(&failed, "2.4.2", true, false));
    }

    #[test]
    fn update_by_itself_waits_for_every_editor_window() {
        assert_eq!(BackupRound::new(1, Vec::new()).outcome(), Some(true));
        let windows = vec!["wb-main".to_string(), "wb-2".to_string()];
        let mut round = BackupRound::new(7, windows.clone());
        assert_eq!(round.id(), 7);
        assert_eq!(round.outcome(), None);
        round.answer(7, "wb-main", true);
        assert_eq!(round.outcome(), None, "wb-2 has not answered");
        round.answer(6, "wb-2", false);
        assert_eq!(round.outcome(), None, "an answer to an older round");
        round.answer(7, "update", false);
        assert_eq!(round.outcome(), None, "a window that was not asked");
        round.answer(7, "wb-main", false);
        assert_eq!(round.outcome(), None, "a second answer");
        round.answer(7, "wb-2", true);
        assert_eq!(round.outcome(), Some(true));
        let mut refused = BackupRound::new(8, windows);
        refused.answer(8, "wb-2", false);
        assert_eq!(refused.outcome(), Some(false), "not backed up");
        refused.answer(8, "wb-main", true);
        assert_eq!(refused.outcome(), Some(false));
    }

    #[test]
    fn a_quiet_start_follows_an_automatic_install() {
        let at = 1_798_300_000_000;
        let auto = Attempt {
            version: "2.4.1".into(),
            from: "2.4.0".into(),
            at,
            auto: true,
        };
        assert!(quiet_start(&auto, "2.4.1", at + 20_000), "installed");
        assert!(quiet_start(&auto, "2.4.0", at + 20_000), "failed");
        assert!(!quiet_start(&auto, "2.3.9", at + 20_000), "stale");
        assert!(quiet_start(&auto, "2.4.1", at + 299_999));
        assert!(!quiet_start(&auto, "2.4.1", at + 300_000), "5 min later");
        assert!(quiet_start(&auto, "2.4.1", at - 1_000), "clock went back");
        let manual = Attempt {
            auto: false,
            ..auto
        };
        assert!(!quiet_start(&manual, "2.4.1", at + 20_000), "Update now");
    }

    #[test]
    fn relay_pushes_start_a_check_once() {
        let now = 10_000_000_000;
        let min = 60_000;
        assert!(should_check_on_push(
            true, "2.4.0", "2.4.1", None, None, now
        ));
        assert!(
            !should_check_on_push(false, "2.4.0", "2.4.1", None, None, now),
            "auto off"
        );
        assert!(
            !should_check_on_push(true, "2.4.1", "2.4.1", None, None, now),
            "not newer"
        );
        assert!(
            !should_check_on_push(true, "2.4.2", "2.4.1", None, None, now),
            "older"
        );
        let ready = Some("2.4.1");
        assert!(
            !should_check_on_push(true, "2.4.0", "2.4.1", ready, None, now),
            "ready"
        );
        assert!(should_check_on_push(
            true, "2.4.0", "2.4.2", ready, None, now
        ));
        let recent = Some(("2.4.1", now - 29 * min));
        assert!(!should_check_on_push(
            true, "2.4.0", "2.4.1", None, recent, now
        ));
        let old = Some(("2.4.1", now - 31 * min));
        assert!(should_check_on_push(true, "2.4.0", "2.4.1", None, old, now));
        let other = Some(("2.4.1", now - min));
        assert!(should_check_on_push(
            true, "2.4.0", "2.4.2", None, other, now
        ));
        for t in [0, 1, 24_999, 25_000, now, u64::MAX] {
            let delay = push_delay_ms(t);
            assert!((5_000..30_000).contains(&delay), "{t}: {delay}");
        }
        assert_eq!(push_delay_ms(25_001), 5_001);
    }

    #[test]
    fn errors_in_plain_words() {
        let cases = [
            ("Signature verification failed", SIGNATURE),
            ("minisign error: bad key", SIGNATURE),
            ("The update was signed for version 2.3.1 but ...", SIGNATURE),
            (
                "There is not enough space on the disk. (os error 112)",
                DISK,
            ),
            ("No space left on device (os error 28)", DISK),
            (
                "error sending request for url (https://pc.example.com/x)",
                NETWORK,
            ),
            ("dns error: failed to lookup address", NETWORK),
            ("tcp connect error", NETWORK),
            ("operation timed out", NETWORK),
            (
                "Could not fetch a valid release JSON from the remote",
                NO_UPDATE,
            ),
            (
                "`Download request failed with status: 404 Not Found`",
                NO_UPDATE,
            ),
        ];
        for (raw, want) in cases {
            assert_eq!(plain_error(raw), want, "{raw}");
        }
        assert_eq!(plain_error("boom"), "The update did not work: boom");
    }
}
