//! config.json for the front door (m67 §6.17; config.js, legacyEnv.js): the environment snapshot
//! (`VSCONTROL_*` → `TERMPOCKET_*`), the config folder rule, the load that fills defaults and
//! rewrites the file only when config.js would (order-preserving, unknown keys kept), the runtime
//! view, the `pty.setDefaultShell` writer, and the [`RuntimeConfig`] every front-door module reads.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{Number, Value};

use crate::door::LineFn;
use crate::jsonfile::{self, OValue};
use crate::routes::Routes;
use crate::util::{b64url, js_len, js_trim, now_ms, random_bytes};

pub(crate) const DEFAULT_PORT: u16 = 8765;
pub(crate) const DEFAULT_HOST: &str = "127.0.0.1";
pub(crate) const DEFAULT_SHELL: &str = "powershell.exe";
pub(crate) const DEFAULT_SCROLLBACK: u64 = 262_144;
/// `screen` defaults in file order.
const SCREEN_DEFAULTS: [(&str, i64); 3] = [("fps", 2), ("quality", 50), ("maxWidth", 1280)];
/// The keys a rewrite puts first (config.js:266-276).
const FIRST_KEYS: [&str; 7] = [
    "port",
    "host",
    "token",
    "machineId",
    "defaultShell",
    "scrollbackBytes",
    "screen",
];
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// A shell path longer than this is refused (shellSetting.js).
pub(crate) const SHELL_MAX_CHARS: usize = 1024;

/// The process environment, read once at start (the process environment is never modified).
#[derive(Debug, Clone, Default)]
pub(crate) struct Env {
    vars: HashMap<String, String>,
}

impl Env {
    /// The current process environment.
    pub(crate) fn capture() -> Env {
        let vars = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        Env { vars }
    }

    #[cfg(test)]
    pub(crate) fn from_pairs(pairs: &[(&str, &str)]) -> Env {
        let vars = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        Env { vars }
    }

    fn raw(&self, key: &str) -> Option<&str> {
        self.vars.get(key).map(String::as_str)
    }

    /// `TERMPOCKET_<name>`, else the pre-rename `VSCONTROL_<name>` (config.js `envValue`).
    pub(crate) fn value(&self, name: &str) -> Option<&str> {
        let new = self.raw(&format!("TERMPOCKET_{name}"));
        new.or_else(|| self.raw(&format!("VSCONTROL_{name}")))
    }
}

/// The config folder when the caller gave none (config.js `getConfigDir`): `TERMPOCKET_HOME`,
/// else `%APPDATA%\TermPocket`; on macOS without APPDATA `~/Library/Application Support/TermPocket`
/// unless `~/AppData/Roaming/TermPocket/config.json` exists. (The VSControl folder migration is not
/// ported, D16.)
#[allow(dead_code)] // the host and the bin always name the folder; kept for the rule's tests
pub(crate) fn default_config_dir(env: &Env, mac: bool) -> Option<PathBuf> {
    if let Some(home) = env.value("HOME").filter(|h| !h.is_empty()) {
        let p = PathBuf::from(home);
        return Some(if p.is_absolute() {
            p
        } else {
            std::env::current_dir().ok()?.join(p)
        });
    }
    let user_home = env
        .raw("USERPROFILE")
        .or_else(|| env.raw("HOME"))
        .map(PathBuf::from);
    let app_data = match env.raw("APPDATA").filter(|a| !a.is_empty()) {
        Some(a) => PathBuf::from(a),
        None => user_home.clone()?.join("AppData").join("Roaming"),
    };
    if mac && env.raw("APPDATA").is_none_or(str::is_empty) {
        let old = app_data.join("TermPocket");
        if old.join("config.json").exists() {
            return Some(old);
        }
        let mac_dir = user_home?.join("Library").join("Application Support");
        return Some(mac_dir.join("TermPocket"));
    }
    Some(app_data.join("TermPocket"))
}

/// What config.json gave, after defaults and the runtime rules.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Loaded {
    pub config_path: PathBuf,
    /// The bound port asked for (0 for tests).
    pub port: u16,
    pub host: String,
    pub token: String,
    pub machine_id: String,
    /// Validated as config.js does (no effect since M5: ptyd keeps the history).
    #[cfg_attr(not(test), allow(dead_code))]
    pub scrollback_bytes: u64,
    /// `{"screen": <the screen object>}` (what `screen::screen_defaults` reads).
    pub screen: Value,
    /// `allowedHosts` strings (URLs or `host[:port]`).
    pub allowed_hosts: Vec<String>,
    /// The user's `publicUrl` (config or env), trimmed, trailing `/` removed; empty → none.
    pub public_url: Option<String>,
    /// `nodeFallback` is present (it has no effect from M7; logged once).
    pub node_fallback: bool,
    /// The file was (re)written because something had to be filled in.
    #[cfg_attr(not(test), allow(dead_code))]
    pub rewritten: bool,
}

/// A config.json value as JavaScript's `Number(v)` sees it.
fn js_number_of(v: &OValue) -> f64 {
    match v {
        OValue::Null => 0.0,
        OValue::Bool(b) => f64::from(u8::from(*b)),
        OValue::Num(n) => n.as_f64().unwrap_or(f64::NAN),
        OValue::Str(s) => js_number_text(s),
        OValue::Arr(_) => js_number_text(&v.js_string()),
        OValue::Obj(_) => f64::NAN,
    }
}

/// `Number(text)`: trimmed, empty → 0, `0x`/`0o`/`0b` prefixes, `Infinity`, else a decimal.
pub(crate) fn js_number_text(text: &str) -> f64 {
    let t = js_trim(text);
    if t.is_empty() {
        return 0.0;
    }
    let radix = |p: &str, r: u32| u64::from_str_radix(p, r).map_or(f64::NAN, |n| n as f64);
    let lower = t.to_ascii_lowercase();
    if let Some(h) = lower.strip_prefix("0x") {
        return radix(h, 16);
    }
    if let Some(o) = lower.strip_prefix("0o") {
        return radix(o, 8);
    }
    if let Some(b) = lower.strip_prefix("0b") {
        return radix(b, 2);
    }
    match t.trim_start_matches(['+', '-']) {
        "Infinity" => {
            return if t.starts_with('-') {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            };
        }
        rest if rest
            .chars()
            .any(|c| c.is_ascii_alphabetic() && c != 'e' && c != 'E') =>
        {
            return f64::NAN;
        }
        _ => {}
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// `JSON.stringify(v)` of a config value (error texts).
fn json_text(v: &OValue) -> String {
    jsonfile::to_text(v)
        .trim_end()
        .replace("\n  ", "")
        .replace('\n', "")
}

/// config.js `parsePort`.
fn parse_port(value: &OValue, source: &str) -> Result<u16, String> {
    let n = js_number_of(value);
    if n.is_finite() && n.fract() == 0.0 && (0.0..=65535.0).contains(&n) {
        // In range and integral: exact.
        return Ok(n as u16);
    }
    let shown = match value {
        OValue::Str(s) => serde_json::to_string(s).unwrap_or_default(),
        other => json_text(other),
    };
    Err(format!("invalid port {shown} from {source}"))
}

/// `^[0-9A-Za-z_-]{8,64}$` (a machine id kept as written).
pub(crate) fn machine_id_ok(id: &str) -> bool {
    (8..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A ULID-shaped id (config.js `generateMachineId`): 10 Crockford characters of the time in ms,
/// then 16 random ones.
pub(crate) fn generate_machine_id(now: u64) -> Result<String, String> {
    let mut t = now;
    let mut time = [b'0'; 10];
    for slot in time.iter_mut().rev() {
        *slot = CROCKFORD[(t % 32) as usize];
        t /= 32;
    }
    let bytes = random_bytes(16)?;
    let mut out = String::from_utf8_lossy(&time).into_owned();
    out.extend(
        bytes
            .iter()
            .map(|b| char::from(CROCKFORD[usize::from(b & 31)])),
    );
    Ok(out)
}

/// 32 random bytes, base64url (config.js `generateToken`).
pub(crate) fn generate_token() -> Result<String, String> {
    Ok(b64url(&random_bytes(32)?))
}

fn number(n: i64) -> OValue {
    OValue::Num(Number::from(n))
}

fn set_field(fields: &mut Vec<(String, OValue)>, key: &str, v: OValue) {
    match fields.iter_mut().find(|(k, _)| k == key) {
        Some(slot) => slot.1 = v,
        None => fields.push((key.to_string(), v)),
    }
}

fn field<'a>(fields: &'a [(String, OValue)], key: &str) -> Option<&'a OValue> {
    fields.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

/// Fills what config.js fills (its key order kept); `true` when anything was filled in.
fn fill_defaults(fields: &mut Vec<(String, OValue)>) -> Result<bool, String> {
    let mut dirty = false;
    let defaults = [
        ("port", number(i64::from(DEFAULT_PORT))),
        ("host", OValue::Str(DEFAULT_HOST.to_string())),
        ("defaultShell", OValue::Str(DEFAULT_SHELL.to_string())),
        ("scrollbackBytes", number(DEFAULT_SCROLLBACK as i64)),
        ("screen", screen_defaults()),
    ];
    for (key, value) in defaults {
        if field(fields, key).is_none() {
            fields.push((key.to_string(), value));
            dirty = true;
        }
    }
    let screen = match field(fields, "screen") {
        Some(OValue::Obj(inner)) => {
            let mut inner = inner.clone();
            for (key, value) in SCREEN_DEFAULTS {
                if field(&inner, key).is_none() {
                    inner.push((key.to_string(), number(value)));
                    dirty = true;
                }
            }
            OValue::Obj(inner)
        }
        _ => {
            dirty = true;
            screen_defaults()
        }
    };
    set_field(fields, "screen", screen);
    let token_ok = matches!(field(fields, "token"), Some(OValue::Str(t)) if js_len(t) >= 16);
    if !token_ok {
        set_field(fields, "token", OValue::Str(generate_token()?));
        dirty = true;
    }
    let id_ok = matches!(field(fields, "machineId"), Some(OValue::Str(m)) if machine_id_ok(m));
    if !id_ok {
        let id = generate_machine_id(now_ms())?;
        set_field(fields, "machineId", OValue::Str(id));
        dirty = true;
    }
    Ok(dirty)
}

fn screen_defaults() -> OValue {
    let fields = SCREEN_DEFAULTS
        .iter()
        .map(|(k, v)| ((*k).to_string(), number(*v)))
        .collect();
    OValue::Obj(fields)
}

/// The rewrite order: the seven first keys, then the rest in file order.
fn ordered(fields: &[(String, OValue)]) -> OValue {
    let mut out: Vec<(String, OValue)> = Vec::new();
    for key in FIRST_KEYS {
        if let Some(v) = field(fields, key) {
            out.push((key.to_string(), v.clone()));
        }
    }
    for (k, v) in fields {
        if !FIRST_KEYS.contains(&k.as_str()) {
            out.push((k.clone(), v.clone()));
        }
    }
    OValue::Obj(out)
}

/// Loads `<dir>/config.json` (creating the folder and the file when needed). An invalid file is
/// never overwritten: the error becomes the `fatal` line (`ECONFIG`).
pub(crate) fn load(dir: &Path, env: &Env) -> Result<Loaded, String> {
    let file = dir.join("config.json");
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let stored = match std::fs::read_to_string(&file) {
        Ok(text) => {
            let doc = jsonfile::parse(&text)
                .map_err(|e| format!("config file {} is not valid JSON: {e}", file.display()))?;
            match doc {
                OValue::Obj(fields) => Some(fields),
                _ => {
                    let shown = file.display();
                    return Err(format!("config file {shown} must contain a JSON object"));
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("cannot read {}: {e}", file.display())),
    };
    let mut fields = stored.clone().unwrap_or_default();
    let filled = fill_defaults(&mut fields)?;
    let rewritten = stored.is_none() || filled;
    if rewritten {
        jsonfile::write_atomic(&file, &ordered(&fields))?;
    }
    runtime(file, &fields, env, rewritten)
}

/// The runtime view of the stored fields (config.js:280-297; env overrides are never written).
fn runtime(
    config_path: PathBuf,
    fields: &[(String, OValue)],
    env: &Env,
    rewritten: bool,
) -> Result<Loaded, String> {
    let port = match env.value("PORT") {
        Some(p) => parse_port(&OValue::Str(p.to_string()), "TERMPOCKET_PORT")?,
        None => parse_port(
            field(fields, "port").unwrap_or(&OValue::Null),
            "config.port",
        )?,
    };
    let mut host = field(fields, "host")
        .and_then(OValue::as_str)
        .map(String::from);
    if let Some(h) = env.value("HOST").filter(|h| !h.is_empty()) {
        host = Some(h.to_string());
    }
    let host = host
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| DEFAULT_HOST.to_string());
    let mut public = field(fields, "publicUrl").cloned();
    if let Some(p) = env.value("PUBLIC_URL").filter(|p| !p.is_empty()) {
        public = Some(OValue::Str(p.to_string()));
    }
    let public_url = match public {
        Some(OValue::Str(s)) => Some(js_trim(&s).trim_end_matches('/').to_string()),
        _ => None,
    }
    .filter(|s| !s.is_empty());
    let sb = js_number_of(field(fields, "scrollbackBytes").unwrap_or(&OValue::Null));
    let scrollback_bytes = if sb.is_finite() && sb >= 1024.0 {
        sb.floor().min(u64::MAX as f64) as u64
    } else {
        DEFAULT_SCROLLBACK
    };
    let screen = field(fields, "screen").map_or(Value::Null, jsonfile::to_value);
    let allowed_hosts = match field(fields, "allowedHosts") {
        Some(OValue::Arr(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        _ => Vec::new(),
    };
    Ok(Loaded {
        config_path,
        port,
        host,
        token: text(fields, "token").to_string(),
        machine_id: text(fields, "machineId").to_string(),
        scrollback_bytes,
        screen: serde_json::json!({ "screen": screen }),
        allowed_hosts,
        public_url,
        node_fallback: field(fields, "nodeFallback").is_some(),
        rewritten,
    })
}

/// A string field, or `""`.
fn text<'a>(fields: &'a [(String, OValue)], key: &str) -> &'a str {
    field(fields, key)
        .and_then(OValue::as_str)
        .unwrap_or_default()
}

/// shellSetting.js `cleanShell`: the stored form of a `shell` parameter (`null`/empty: the factory
/// default), or `None` when it is not acceptable.
pub(crate) fn clean_shell(v: Option<&Value>) -> Option<String> {
    let s = match v {
        None | Some(Value::Null) => return Some(DEFAULT_SHELL.to_string()),
        Some(Value::String(s)) => s,
        Some(_) => return None,
    };
    let t = js_trim(s);
    // One pair of surrounding quotes is dropped (Explorer's "Copy as path").
    let unquoted = match t.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        Some(inner) if !inner.contains('"') => inner,
        _ => t,
    };
    let t = js_trim(unquoted);
    if t.is_empty() {
        return Some(DEFAULT_SHELL.to_string());
    }
    let control = t.chars().any(|c| (c as u32) < 0x20 || c == '\u{7f}');
    if js_len(t) > SHELL_MAX_CHARS || control {
        return None;
    }
    Some(t.to_string())
}

/// shellSetting.js `writeDefaultShell`: `defaultShell` set in place, every other key kept.
pub(crate) fn write_default_shell(file: &Path, shell: &str) -> Result<(), String> {
    let shown = file.display();
    let text = std::fs::read_to_string(file).map_err(|e| format!("cannot read {shown}: {e}"))?;
    let doc = jsonfile::parse(&text)
        .map_err(|e| format!("config file {shown} is not valid JSON: {e}"))?;
    let OValue::Obj(mut fields) = doc else {
        return Err(format!("config file {shown} must contain a JSON object"));
    };
    if field(&fields, "defaultShell").and_then(OValue::as_str) == Some(shell) {
        return Ok(());
    }
    set_field(&mut fields, "defaultShell", OValue::Str(shell.to_string()));
    jsonfile::write_atomic(file, &OValue::Obj(fields))
}

/// The door's clock: the wall clock plus what `test.clock` advanced (test knobs only).
#[derive(Clone, Default)]
pub(crate) struct Clock {
    offset: Arc<AtomicU64>,
}

impl Clock {
    pub(crate) fn now(&self) -> u64 {
        now_ms().saturating_add(self.offset.load(Ordering::SeqCst))
    }

    /// `{"t":"test.clock","advanceMs":N}`.
    pub(crate) fn advance(&self, ms: u64) {
        self.offset.fetch_add(ms, Ordering::SeqCst);
    }
}

/// The front door's test knobs (m67 §11.6); all `None`/false in a build without `test-knobs`.
#[allow(dead_code)] // the transport knobs are read by the front door (WP5)
#[derive(Debug, Clone, Default)]
pub(crate) struct ServeKnobs {
    /// `--test`: stdin `test.clock` lines are honoured.
    pub test: bool,
    pub auth_timeout_ms: Option<u64>,
    /// `--test-rate-limit max,windowMs`.
    pub rate_limit: Option<(u32, u64)>,
    pub vsc_call_timeout_ms: Option<u64>,
    pub pair_approval_ms: Option<u64>,
    /// `--test-echo`: the `/__echo` endpoint (Autobahn).
    pub test_echo: bool,
}

/// Everything the front-door modules read about this PC and its configuration
/// (`FrontDoorDeps.cfg`).
#[allow(dead_code)] // several fields are read by the front door's transport (WP5) only
pub(crate) struct RuntimeConfig {
    pub config_dir: PathBuf,
    pub config_path: PathBuf,
    pub data_dir: PathBuf,
    /// The port asked for (`ready` carries the bound one).
    pub port: u16,
    pub host: String,
    /// The master token (registered for redaction).
    pub token: String,
    pub machine_id: String,
    /// config.json `allowedHosts`.
    pub allowed_hosts: Vec<String>,
    /// The user's `publicUrl` (config or `TERMPOCKET_PUBLIC_URL`); the runtime one is in
    /// [`Routes`].
    pub user_public_url: Option<String>,
    /// The app version (display only).
    pub version: String,
    /// What `auth`, pairing and the sync device name show (demo mode: `DEV-PC`, `you`).
    pub hostname: String,
    pub user: String,
    /// `win32` / `darwin` / `linux`, as Node's `process.platform`.
    pub platform: &'static str,
    pub knobs: ServeKnobs,
    /// Relay, Tailscale and manual origins; the runtime `publicUrl`; the bound port.
    pub routes: Arc<Routes>,
    /// One managed line (D10): `device.connected` and the pairing lines go out here.
    pub on_line: LineFn,
    pub clock: Clock,
}

/// Node's `process.platform`.
pub(crate) fn platform() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("tp-door-config-{name}-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_new_config_is_created_in_order() {
        let dir = temp("new");
        let loaded = load(&dir, &Env::default()).unwrap();
        assert!(loaded.rewritten);
        assert_eq!(loaded.port, 8765);
        assert_eq!(loaded.host, "127.0.0.1");
        assert_eq!(js_len(&loaded.token), 43);
        assert_eq!(loaded.machine_id.len(), 26);
        let text = std::fs::read_to_string(dir.join("config.json")).unwrap();
        let keys: Vec<usize> = FIRST_KEYS
            .iter()
            .map(|k| text.find(&format!("\"{k}\"")).unwrap())
            .collect();
        assert!(keys.windows(2).all(|w| w[0] < w[1]), "{text}");
        assert!(text.contains("\"screen\": {\n    \"fps\": 2,\n    \"quality\": 50,"));
        // A second load fills nothing: the file is left as it is.
        let again = load(&dir, &Env::default()).unwrap();
        assert!(!again.rewritten);
        assert_eq!(again.token, loaded.token);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_keys_and_nesting_survive_a_fill() {
        let dir = temp("keep");
        let text = "\u{feff}{\"x-handover\":{\"b\":1,\"a\":2},\"token\":\"0123456789abcdefXYZ\",\
                    \"screen\":{\"quality\":70},\"port\":9000}";
        std::fs::write(dir.join("config.json"), text).unwrap();
        let loaded = load(&dir, &Env::default()).unwrap();
        assert!(loaded.rewritten, "machineId and defaults were missing");
        assert_eq!(loaded.port, 9000);
        assert_eq!(loaded.token, "0123456789abcdefXYZ");
        let out = std::fs::read_to_string(dir.join("config.json")).unwrap();
        let doc = jsonfile::parse(&out).unwrap();
        let OValue::Obj(fields) = &doc else { panic!() };
        let names: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(&names[..7], &FIRST_KEYS);
        assert_eq!(names[7], "x-handover");
        assert!(out.contains("\"x-handover\": {\n    \"b\": 1,\n    \"a\": 2\n  }"));
        let screen = doc.get("screen").unwrap();
        let OValue::Obj(s) = screen else { panic!() };
        let order: Vec<&str> = s.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(order, ["quality", "fps", "maxWidth"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bad_file_is_never_overwritten() {
        let dir = temp("bad");
        std::fs::write(dir.join("config.json"), "{nope").unwrap();
        let e = load(&dir, &Env::default()).unwrap_err();
        assert!(e.contains("is not valid JSON"), "{e}");
        assert_eq!(
            std::fs::read_to_string(dir.join("config.json")).unwrap(),
            "{nope"
        );
        std::fs::write(dir.join("config.json"), "[1]").unwrap();
        let e = load(&dir, &Env::default()).unwrap_err();
        assert!(e.ends_with("must contain a JSON object"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn env_overrides_are_runtime_only() {
        let dir = temp("env");
        load(&dir, &Env::default()).unwrap();
        let env = Env::from_pairs(&[
            ("VSCONTROL_PORT", "0"),
            ("TERMPOCKET_HOST", "0.0.0.0"),
            ("TERMPOCKET_PUBLIC_URL", "  https://pc.example.com//  "),
        ]);
        let loaded = load(&dir, &env).unwrap();
        assert_eq!(loaded.port, 0);
        assert_eq!(loaded.host, "0.0.0.0");
        assert_eq!(loaded.public_url.as_deref(), Some("https://pc.example.com"));
        let text = std::fs::read_to_string(dir.join("config.json")).unwrap();
        assert!(text.contains("\"port\": 8765") && !text.contains("publicUrl"));
        let both = Env::from_pairs(&[("TERMPOCKET_PORT", "1234"), ("VSCONTROL_PORT", "99")]);
        assert_eq!(load(&dir, &both).unwrap().port, 1234);
        let bad = Env::from_pairs(&[("TERMPOCKET_PORT", "70000")]);
        let e = load(&dir, &bad).unwrap_err();
        assert_eq!(e, "invalid port \"70000\" from TERMPOCKET_PORT");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn numbers_as_javascript_reads_them() {
        assert_eq!(js_number_text(" 12 "), 12.0);
        assert_eq!(js_number_text(""), 0.0);
        assert_eq!(js_number_text("0x10"), 16.0);
        assert!(js_number_text("12px").is_nan());
        assert!(js_number_text("inf").is_nan());
        assert_eq!(js_number_text("-Infinity"), f64::NEG_INFINITY);
        let bad = parse_port(&OValue::Num(Number::from_f64(1.5).unwrap()), "config.port");
        assert_eq!(bad.unwrap_err(), "invalid port 1.5 from config.port");
        assert_eq!(parse_port(&OValue::Bool(true), "config.port").unwrap(), 1);
    }

    #[test]
    fn machine_ids_and_shells() {
        let id = generate_machine_id(0).unwrap();
        assert!(id.starts_with("0000000000"));
        assert_eq!(id.len(), 26);
        assert!(machine_id_ok("abc_DEF-12"));
        assert!(!machine_id_ok("short"));
        assert!(!machine_id_ok("has space!"));
        let shell = |v: Value| clean_shell(Some(&v));
        assert_eq!(shell(Value::Null).as_deref(), Some("powershell.exe"));
        assert_eq!(
            shell(Value::from("  \"C:\\Program Files\\Git\\bin\\bash.exe\" ")).as_deref(),
            Some("C:\\Program Files\\Git\\bin\\bash.exe")
        );
        assert_eq!(shell(Value::from("   ")).as_deref(), Some("powershell.exe"));
        assert_eq!(shell(Value::from("a\u{1}b")), None);
        assert_eq!(shell(Value::from(3)), None);
        assert_eq!(shell(Value::from("x".repeat(1025))), None);
    }

    #[test]
    fn the_default_shell_is_written_in_place() {
        let dir = temp("shell");
        let file = dir.join("config.json");
        std::fs::write(&file, "{\"a\":1,\"defaultShell\":\"x\",\"z\":[]}").unwrap();
        write_default_shell(&file, "pwsh.exe").unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert_eq!(
            text,
            "{\n  \"a\": 1,\n  \"defaultShell\": \"pwsh.exe\",\n  \"z\": []\n}\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_config_folder_rule() {
        let env = Env::from_pairs(&[("APPDATA", "/ad")]);
        let win = default_config_dir(&env, false).unwrap();
        assert_eq!(win, PathBuf::from("/ad").join("TermPocket"));
        let home = std::env::temp_dir().join("tp-home-x");
        let env = Env::from_pairs(&[("VSCONTROL_HOME", home.to_str().unwrap())]);
        assert_eq!(default_config_dir(&env, true).unwrap(), home);
        let env = Env::from_pairs(&[("HOME", "/Users/nobody-here")]);
        let mac = default_config_dir(&env, true).unwrap();
        let want = PathBuf::from("/Users/nobody-here")
            .join("Library")
            .join("Application Support")
            .join("TermPocket");
        assert_eq!(mac, want);
    }

    #[test]
    fn the_test_clock_moves_forward() {
        let clock = Clock::default();
        let before = clock.now();
        clock.advance(60_000);
        assert!(clock.now() >= before + 60_000);
    }

    /// Keys of an object, in file order.
    fn keys_of(v: Option<&OValue>) -> Vec<String> {
        match v {
            Some(OValue::Obj(fields)) => fields.iter().map(|(k, _)| k.clone()).collect(),
            _ => Vec::new(),
        }
    }

    fn strings_of(v: &Value) -> Vec<String> {
        let items = v.as_array().cloned().unwrap_or_default();
        items
            .iter()
            .filter_map(|s| s.as_str().map(String::from))
            .collect()
    }

    fn env_of(v: &Value) -> Env {
        let mut env = Env::default();
        for (k, val) in v.as_object().into_iter().flatten() {
            if let Some(s) = val.as_str() {
                env.vars.insert(k.clone(), s.to_string());
            }
        }
        env
    }

    fn token_shaped(t: &str) -> bool {
        let b64 = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
        t.len() == 43 && t.bytes().all(b64)
    }

    fn id_shaped(t: &str) -> bool {
        t.len() == 26 && t.bytes().all(|b| CROCKFORD.contains(&b))
    }

    /// One `load` case of the shared vectors that loaded.
    fn check_vector(c: &Value, loaded: &Loaded, original: Option<&str>, after: &str) {
        let r = &c["runtime"];
        if let Some(port) = r.get("port") {
            assert_eq!(Some(u64::from(loaded.port)), port.as_u64(), "{c}");
        }
        if let Some(host) = r.get("host") {
            assert_eq!(Some(loaded.host.as_str()), host.as_str(), "{c}");
        }
        if let Some(url) = r.get("publicUrl") {
            assert_eq!(loaded.public_url.as_deref(), url.as_str(), "{c}");
        }
        if let Some(sb) = r.get("scrollbackBytes") {
            assert_eq!(Some(loaded.scrollback_bytes), sb.as_u64(), "{c}");
        }
        if let Some(screen) = r.get("screen") {
            assert_eq!(&loaded.screen["screen"], screen, "{c}");
        }
        if let Some(rewritten) = c["rewritten"].as_bool() {
            assert_eq!(loaded.rewritten, rewritten, "{c}");
        }
        if !loaded.rewritten {
            assert_eq!(Some(after), original, "{c}: byte-identical");
        }
        let stored = jsonfile::parse(after).unwrap();
        if let Some(keys) = c.get("storedKeys") {
            assert_eq!(keys_of(Some(&stored)), strings_of(keys), "{c}");
        }
        for (k, want) in c["stored"].as_object().into_iter().flatten() {
            let got = stored.get(k).map(jsonfile::to_value);
            assert_eq!(got.as_ref(), Some(want), "{c}: {k}");
        }
        for (k, want) in c["nestedKeys"].as_object().into_iter().flatten() {
            assert_eq!(keys_of(stored.get(k)), strings_of(want), "{c}: {k}");
        }
        let first = original.and_then(|t| jsonfile::parse(t).ok());
        let first = first.map_or(Value::Null, |f| jsonfile::to_value(&f));
        let token = Some(loaded.token.as_str());
        let kept = stored.get("token").and_then(OValue::as_str);
        assert_eq!(kept, token, "{c}");
        match c["token"].as_str() {
            Some("kept") => assert_eq!(first["token"].as_str(), token, "{c}"),
            Some("generated") => assert!(token_shaped(&loaded.token), "{c}"),
            _ => {}
        }
        let id = Some(loaded.machine_id.as_str());
        let kept = stored.get("machineId").and_then(OValue::as_str);
        assert_eq!(kept, id, "{c}");
        match c["machineId"].as_str() {
            Some("kept") => assert_eq!(first["machineId"].as_str(), id, "{c}"),
            Some("generated") => assert!(id_shaped(&loaded.machine_id), "{c}"),
            _ => {}
        }
    }

    /// agent/test/vectors/config.json (m67 §11.2; shared with core.test.mjs): every file the
    /// user may have loads as config.js loads it, and is rewritten only when config.js would.
    #[test]
    fn the_shared_config_vectors() {
        let text = include_str!("../../../agent/test/vectors/config.json");
        let v: Value = serde_json::from_str(text).unwrap();
        let cases = v["cases"]["load"].as_array().unwrap();
        for (i, c) in cases.iter().enumerate() {
            let dir = temp(&format!("vector-{i}"));
            let file = dir.join("config.json");
            let original = c["file"].as_str();
            if let Some(body) = original {
                std::fs::write(&file, body).unwrap();
            }
            let loaded = load(&dir, &env_of(&c["env"]));
            let after = std::fs::read_to_string(&file).ok();
            if let Some(error) = c["error"].as_str() {
                let e = loaded.unwrap_err();
                assert!(e.contains(error), "{c}: {e}");
                assert_eq!(after.as_deref(), original, "{c}: never overwritten");
            } else {
                let loaded = loaded.unwrap();
                check_vector(c, &loaded, original, after.as_deref().unwrap_or_default());
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
