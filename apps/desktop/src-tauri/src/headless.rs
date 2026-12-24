//! The hidden `engine` subcommand, M6 form (m67 D3, §2.7, review RC7):
//! `TermPocket engine --managed --home <config> --data <data> --engine-dir <dir> [--ptyd <exe>]
//! [--sync-key-file <path>] [--helper-dir <dir>]`.
//!
//! Runs the host glue that ships in the M6 build without a tray or windows: tp-services (its pipe
//! not bound), the terminal host (only with `--ptyd`), the door in its Proxy mode, then the Node
//! engine through the same `Supervisor` the tray uses, handed the door's pipe. Prints the
//! supervisor's status (as `engine`, `ready`, `relay` and `fatal` lines) and the door's own lines
//! on stdout, one JSON object per line; logs go to stderr (the engine's own log to
//! `<data>/logs/engine.log`). Exits 0 on stdin EOF after the quit order: engine, door, services.
//! No tray, autostart, migration or keychain: the sync key comes only from `--sync-key-file`.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use serde_json::{json, Value};
use termpocket_desktop_core::engine::{
    self, EngineSetup, EngineState, EngineStatus, Listener, Supervisor,
};
use termpocket_desktop_core::paths::Paths;

const USAGE: &str = "usage: TermPocket engine --managed --home <config> --data <data> \
                     --engine-dir <dir> [--ptyd <exe>] [--sync-key-file <path>] \
                     [--helper-dir <dir>] (absolute paths)";

/// The ptyd a test names is used whatever its version.
const ANY_PTYD: &str = "0.0.0";

struct Args {
    home: PathBuf,
    data: PathBuf,
    engine_dir: PathBuf,
    ptyd: Option<PathBuf>,
    sync_key_file: Option<PathBuf>,
    helper_dir: Option<PathBuf>,
}

/// The arguments after `engine`; returns the exit code.
pub fn run(raw: &[OsString]) -> i32 {
    let Some(args) = parse(raw) else {
        err_line(USAGE);
        return 2;
    };
    let paths = Paths::from_dirs(args.home.clone(), args.data.clone());
    if let Err(e) = paths.ensure() {
        return fatal(&format!("cannot create the folders: {e}"));
    }
    let version = env!("CARGO_PKG_VERSION").to_string();
    let log: tp_services::LogFn = Arc::new(|line: &str| err_line(line));
    let config = tp_services::Config {
        config_dir: paths.config_dir.clone(),
        data_dir: paths.data_dir.clone(),
        pipe: None,
        bind_pipe: false,
        version: version.clone(),
        log: Some(Arc::clone(&log)),
    };
    let services = match tp_services::start(config) {
        Ok(services) => services,
        Err(e) => return fatal(&e),
    };
    if let Some(file) = args.sync_key_file.clone() {
        services.set_key_provider(Arc::new(move || read_key(&file)));
    }
    // The door's lines reach the supervisor once it exists (the engine, which makes the door
    // emit, starts after that).
    let slot: Arc<OnceLock<Supervisor>> = Arc::new(OnceLock::new());
    let door_slot = Arc::clone(&slot);
    let on_line: tp_door::LineFn = Arc::new(move |line: &str| {
        out_line(line);
        if let Some(supervisor) = door_slot.get() {
            supervisor.external_line(line);
        }
    });
    let door_cfg = tp_door::DoorConfig {
        config_dir: paths.config_dir.clone(),
        data_dir: paths.data_dir.clone(),
        version: version.clone(),
        services: services.clone(),
        mode: tp_door::DoorMode::Proxy { pipe: None },
        web_root: None,
        helper_dir: args.helper_dir.clone(),
        demo_dir: None,
        on_line,
        log,
        host_pid: std::process::id(),
    };
    let door = match tp_door::start(door_cfg) {
        Ok(door) => door,
        Err(e) => {
            services.shutdown();
            return fatal(&e);
        }
    };
    let handoff = match door.handoff_line() {
        Ok(line) => line,
        Err(e) => {
            door.stop();
            services.shutdown();
            return fatal(&e);
        }
    };
    let setup = EngineSetup {
        paths: paths.clone(),
        source: Some(args.engine_dir.clone()),
        version: engine::bundled_version(&args.engine_dir, &version),
        services_line: Some(handoff),
    };
    let supervisor = Supervisor::new(setup, status_printer());
    let _ = slot.set(supervisor.clone());
    if let Some(exe) = args.ptyd.clone() {
        start_terminals(&services, &supervisor, &paths, exe);
    }
    if let Err(e) = supervisor.start() {
        door.stop();
        services.shutdown();
        return fatal(&e);
    }
    let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
    supervisor.stop();
    door.stop();
    services.shutdown();
    0
}

/// `--ptyd`: tp-services finds or starts that terminal host, with the staged engine's Node host
/// as the fallback (as the tray does).
fn start_terminals(
    services: &tp_services::Services,
    supervisor: &Supervisor,
    paths: &Paths,
    exe: PathBuf,
) {
    let node_fallback = match supervisor.prepare() {
        Ok(dir) => {
            let script = dir.join("agent").join("src").join("ptyhost.js");
            Some((dir.join(engine::NODE_BIN), script))
        }
        Err(e) => {
            err_line(&format!("engine: {e}"));
            None
        }
    };
    let plain_child = std::env::var_os("TERMPOCKET_PTYD_SPAWN").is_some_and(|v| v == "child");
    let cfg = tp_services::PtydConfig {
        exe: Some(exe),
        version: ANY_PTYD.to_string(),
        config_dir: paths.config_dir.clone(),
        node_fallback,
        plain_child,
    };
    if let Err(e) = services.set_ptyd(cfg) {
        err_line(&format!("ptyd: {e}"));
    }
}

/// Prints what changed in the supervisor's status.
fn status_printer() -> Listener {
    let last: Mutex<Option<EngineStatus>> = Mutex::new(None);
    Box::new(move |status: &EngineStatus| {
        let lines = {
            let mut last = last.lock().unwrap_or_else(PoisonError::into_inner);
            let lines = changes(last.as_ref(), status);
            *last = Some(status.clone());
            lines
        };
        for line in lines {
            out_line(&line.to_string());
        }
    })
}

/// The status lines for a change from `before` to `now`.
fn changes(before: Option<&EngineStatus>, now: &EngineStatus) -> Vec<Value> {
    let mut out = Vec::new();
    let state_changed = match before {
        Some(b) => b.state != now.state,
        None => true,
    };
    if state_changed {
        out.push(json!({"t": "engine", "state": now.state.as_str()}));
    }
    let running = now.state == EngineState::Running;
    let was_ready = match before {
        Some(b) => b.state == EngineState::Running && b.port == now.port,
        None => false,
    };
    if running && !was_ready {
        out.push(json!({
            "t": "ready",
            "port": now.port,
            "host": now.host,
            "machineId": now.machine_id,
            "version": now.version,
        }));
    }
    let detail_changed = match before {
        Some(b) => b.detail != now.detail,
        None => true,
    };
    if let (true, Some(detail)) = (detail_changed, &now.detail) {
        out.push(json!({"t": "fatal", "message": detail}));
    }
    let relay_changed = match before {
        Some(b) => b.relay != now.relay,
        None => true,
    };
    if relay_changed {
        let mut relay = serde_json::to_value(&now.relay).unwrap_or(Value::Null);
        if let Value::Object(map) = &mut relay {
            map.insert("t".to_string(), Value::from("relay"));
            out.push(relay);
        }
    }
    out
}

/// One line on stdout (never panics on a closed pipe).
fn out_line(line: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{line}");
    let _ = stdout.flush();
}

fn err_line(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// `{"t":"fatal","message"}` on stdout, exit code 1.
fn fatal(message: &str) -> i32 {
    out_line(&json!({"t": "fatal", "message": message}).to_string());
    1
}

/// The stored form in `file` (trimmed); no file (or an empty one) → no key.
fn read_key(file: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(file) {
        Ok(text) if text.trim().is_empty() => Ok(None),
        Ok(text) => Ok(Some(text.trim().to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("could not read the sync key file: {e}")),
    }
}

fn absolute(value: &OsStr) -> Option<PathBuf> {
    let path = PathBuf::from(value);
    path.is_absolute().then_some(path)
}

/// `--managed`, `--home`, `--data` and `--engine-dir` are required.
fn parse(raw: &[OsString]) -> Option<Args> {
    let mut managed = false;
    let (mut home, mut data, mut engine_dir) = (None, None, None);
    let (mut ptyd, mut sync_key_file, mut helper_dir) = (None, None, None);
    let mut rest = raw;
    loop {
        match rest {
            [] => break,
            [flag, tail @ ..] if flag == "--managed" => {
                managed = true;
                rest = tail;
            }
            [flag, value, tail @ ..] => {
                match flag.to_str()? {
                    "--home" => home = Some(absolute(value)?),
                    "--data" => data = Some(absolute(value)?),
                    "--engine-dir" => engine_dir = Some(absolute(value)?),
                    "--ptyd" => ptyd = Some(absolute(value)?),
                    "--sync-key-file" => sync_key_file = Some(absolute(value)?),
                    "--helper-dir" => helper_dir = Some(absolute(value)?),
                    _ => return None,
                }
                rest = tail;
            }
            [_] => return None,
        }
    }
    if !managed {
        return None;
    }
    Some(Args {
        home: home?,
        data: data?,
        engine_dir: engine_dir?,
        ptyd,
        sync_key_file,
        helper_dir,
    })
}
