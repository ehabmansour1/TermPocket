//! The windows helper supervisor (m67 §5.1; winhelper.js:136-463): ONE
//! `powershell.exe -File winhelper.ps1` process (it compiles winhelper.cs in memory) serving
//! JSON-line requests on stdin/stdout, started by the first call, restarted with a backoff after
//! a crash, killed after three consecutive timeouts. Also the stand-ins: the demo helper
//! (demo.rs), "not available" off Windows (D14), and the scripted fake helper of the tests
//! (`--fake-helper`, test-knobs). And the dry-run recorder the injecting methods share.
//!
//! Wire: the helper's first line is `{"ready":true,"pid":n,"version":1}` or `{"fatal":"…"}`;
//! requests `{"id":n,"op":"…","args":{…}}`; answers `{"id":n,"ok":true,"r":…}` or
//! `{"id":n,"ok":false,"e":"…"}`, out of order.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::task::JoinHandle;

use crate::demo::{is_demo, DemoHelper};
use crate::jsonfile::{self, OValue};
use crate::log::Log;
use crate::params::{compact, truthy};
use crate::util::{js_len, js_slice, js_trim, lock, now_ms};

/// Add-Type compiles in ~250 ms warm, but AV scanning can make a cold start slow.
const START_TIMEOUT: Duration = Duration::from_secs(45);
const BACKOFF_MIN_MS: u64 = 1000;
const BACKOFF_MAX_MS: u64 = 30_000;
/// A helper that lived this long resets the crash backoff.
const STABLE_RUN: Duration = Duration::from_secs(60);
/// Then the helper is assumed hung and restarted.
const MAX_TIMEOUTS: u32 = 3;
/// Unused this long, the helper stops (PowerShell with the compiled C# holds about 60-100 MB); the
/// next call starts it again, which is no crash (no backoff, not counted as a restart).
const IDLE_STOP: Duration = Duration::from_secs(10 * 60);
const MAX_LINE: usize = 64 * 1024 * 1024;
const MAX_STDERR_LINE: usize = 64 * 1024;
/// Ids wrap to 1 here (`Number.MAX_SAFE_INTEGER - 1`).
const MAX_ID: u64 = (1 << 53) - 2;
/// The dry-run log keeps this many entries.
const DRY_RUN_MAX: usize = 1000;

pub(crate) const DISPOSED: &str = "windows helper disposed";
/// D14: every helper call off Windows.
#[cfg(not(windows))]
const NOT_WINDOWS: &str = "the windows helper is only available on Windows";
#[cfg(windows)]
const NO_HELPER_DIR: &str = "cannot start windows helper: the app has no helper folder";
const HUNG: &str = "helper stopped answering (hung); restarted";

/// What a helper op answers: `r`, or the error text.
pub(crate) type OpResult = Result<Value, String>;
/// A scripted op of the unit tests.
#[cfg(test)]
pub(crate) type OpFuture = std::pin::Pin<Box<dyn std::future::Future<Output = OpResult> + Send>>;
#[cfg(test)]
pub(crate) type ScriptFn = Arc<dyn Fn(String, Value) -> OpFuture + Send + Sync>;
/// Called (never with a lock held) when `status()` may have changed.
pub(crate) type Hook = Arc<dyn Fn() + Send + Sync>;

/// How to start a helper process.
#[cfg_attr(not(any(windows, test, feature = "test-knobs")), allow(dead_code))]
#[derive(Debug, Clone)]
pub(crate) struct Launch {
    pub(crate) program: PathBuf,
    pub(crate) args: Vec<OsString>,
    pub(crate) envs: Vec<(OsString, OsString)>,
}

#[cfg(windows)]
impl Launch {
    /// `powershell.exe -NoProfile -NonInteractive -NoLogo -ExecutionPolicy Bypass -File
    /// <dir>\winhelper.ps1` (it loads winhelper.cs from its own folder). `dir` loses a `\\?\`
    /// prefix first (Tauri's resource folder has one): PowerShell's Join-Path refuses such a
    /// path, so the window app's helper never started (0.8.0 to 0.9.0).
    fn powershell(dir: &std::path::Path) -> Launch {
        let script = dunce::simplified(dir).join("winhelper.ps1");
        let mut args: Vec<OsString> = [
            "-NoProfile",
            "-NonInteractive",
            "-NoLogo",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        args.push(script.into_os_string());
        Launch {
            program: powershell_path(),
            args,
            envs: Vec::new(),
        }
    }
}

/// `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe`, else `powershell.exe` (PATH).
#[cfg(windows)]
fn powershell_path() -> PathBuf {
    let root = ["SystemRoot", "windir"]
        .iter()
        .filter_map(std::env::var_os)
        .find(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from("C:\\Windows"), PathBuf::from);
    let full = root
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    if full.is_file() {
        full
    } else {
        PathBuf::from("powershell.exe")
    }
}

enum Backend {
    #[cfg_attr(not(any(windows, test, feature = "test-knobs")), allow(dead_code))]
    Process(Launch),
    Demo(DemoHelper),
    /// Every call fails with this text (D14 off Windows; no helper folder).
    Unavailable(&'static str),
    #[cfg(test)]
    Script(ScriptFn),
}

struct Pending {
    op: String,
    tx: oneshot::Sender<OpResult>,
}

/// The process of one start.
struct Child {
    gen: u64,
    /// Lines to its stdin; dropping it closes stdin (the helper exits on EOF).
    stdin: Option<mpsc::UnboundedSender<String>>,
    kill: Arc<Notify>,
    exited: watch::Receiver<bool>,
    /// Killed as hung: its exit keeps the `hung` lastError.
    hung: bool,
}

type Handshake = oneshot::Sender<Result<Option<u32>, String>>;
/// The handshake receiver and the spawned pid.
type Spawned = (oneshot::Receiver<Result<Option<u32>, String>>, Option<u32>);
type StartResult = Option<Result<(), String>>;

#[derive(Default)]
struct State {
    disposed: bool,
    child: Option<Child>,
    ready: bool,
    pid: Option<u32>,
    /// The start in flight (single-flight): its result once settled.
    starting: Option<watch::Receiver<StartResult>>,
    handshake: Option<(u64, Handshake)>,
    next_id: u64,
    pending: HashMap<u64, Pending>,
    timeouts: u32,
    /// Consecutive crashes and failed starts (the backoff).
    failures: u32,
    last_failure: Option<Instant>,
    started_at: Option<Instant>,
    starts: u64,
    last_error: Option<String>,
    gen: u64,
    stderr_tail: VecDeque<String>,
    /// The last call written or answered (the idle stop).
    last_used: Option<Instant>,
    /// Stops for being unused (not restarts in the status).
    idle_stops: u64,
}

/// The times of a supervisor (shortened by the unit tests).
#[derive(Debug, Clone, Copy)]
struct Timing {
    start_timeout: Duration,
    backoff_min_ms: u64,
    idle_stop: Duration,
}

impl Default for Timing {
    fn default() -> Timing {
        Timing {
            start_timeout: START_TIMEOUT,
            backoff_min_ms: BACKOFF_MIN_MS,
            idle_stop: IDLE_STOP,
        }
    }
}

/// The windows helper of the door.
pub(crate) struct Helper {
    me: Weak<Helper>,
    backend: Backend,
    log: Log,
    timing: Timing,
    state: Mutex<State>,
    hook: Mutex<Option<Hook>>,
}

impl Helper {
    /// The helper the door uses: the demo helper in demo mode (`demo`: the folder of its desktop
    /// images, tests only), else winhelper.ps1 of `dir` on Windows, else "not available" (D14).
    /// Never starts anything: the first call does.
    pub(crate) fn new(dir: Option<PathBuf>, demo: Option<PathBuf>, log: Log) -> Arc<Helper> {
        let backend = if is_demo() {
            Backend::Demo(DemoHelper::new(demo.as_deref()))
        } else {
            native_backend(dir)
        };
        Helper::build(backend, log, Timing::default())
    }

    /// A helper started with `launch` (the fake helper of `--fake-helper`).
    #[cfg(feature = "test-knobs")]
    pub(crate) fn with_launch(launch: Launch, log: Log) -> Arc<Helper> {
        Helper::build(Backend::Process(launch), log, Timing::default())
    }

    /// A helper that answers every op with `f` (unit tests of the methods).
    #[cfg(test)]
    pub(crate) fn scripted(f: ScriptFn, log: Log) -> Arc<Helper> {
        Helper::build(Backend::Script(f), log, Timing::default())
    }

    fn build(backend: Backend, log: Log, timing: Timing) -> Arc<Helper> {
        Arc::new_cyclic(|me| Helper {
            me: me.clone(),
            backend,
            log: log.scope("winhelper"),
            timing,
            state: Mutex::new(State {
                next_id: 1,
                ..State::default()
            }),
            hook: Mutex::new(None),
        })
    }

    fn changed(&self) {
        let hook = lock(&self.hook).clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// `/status`: `{running, pid, restarts, lastError}` (`demo:true` in demo mode). Never starts
    /// the helper.
    pub(crate) fn status(&self) -> Value {
        match &self.backend {
            Backend::Demo(_) => {
                let disposed = lock(&self.state).disposed;
                json!({"running": !disposed, "pid": null, "restarts": 0, "lastError": null,
                    "demo": true})
            }
            Backend::Unavailable(_) => json!({"running": false, "pid": null, "restarts": 0,
                "lastError": "windows helper not available"}),
            _ => {
                let st = lock(&self.state);
                let running = st.ready && st.child.is_some();
                let pid = if running { st.pid } else { None };
                let restarts = st.starts.saturating_sub(1).saturating_sub(st.idle_stops);
                json!({"running": running, "pid": pid, "restarts": restarts,
                    "lastError": st.last_error})
            }
        }
    }

    /// The running helper's pid (`proc.kill` refuses it).
    pub(crate) fn pid(&self) -> Option<u32> {
        let st = lock(&self.state);
        if st.ready {
            st.pid
        } else {
            None
        }
    }

    /// One op: starts the helper first when needed; `timeout` counts from the write.
    pub(crate) async fn call(&self, op: &str, args: Value, timeout: Duration) -> OpResult {
        let disposed = lock(&self.state).disposed;
        if disposed {
            return Err(DISPOSED.to_string());
        }
        let launch = match &self.backend {
            Backend::Process(launch) => launch,
            Backend::Demo(demo) => return demo.call(op, &args),
            Backend::Unavailable(why) => return Err((*why).to_string()),
            #[cfg(test)]
            Backend::Script(f) => return f(op.to_string(), args).await,
        };
        if op.is_empty() {
            return Err("helper op must be a non-empty string".to_string());
        }
        let args = if args.is_null() { json!({}) } else { args };
        // Twice at most: an idle stop between the start and the write is no failure.
        let mut tries = 0;
        let (id, mut rx) = loop {
            tries += 1;
            self.ensure_started(launch).await?;
            let mut st = lock(&self.state);
            let ready = st.ready;
            let sender = st.child.as_ref().and_then(|c| c.stdin.clone());
            let (true, Some(sender)) = (ready, sender) else {
                if tries < 2 {
                    continue;
                }
                return Err("windows helper is not running".to_string());
            };
            st.last_used = Some(Instant::now());
            let id = st.next_id;
            st.next_id = if id >= MAX_ID { 1 } else { id + 1 };
            let (tx, rx) = oneshot::channel();
            let pending = Pending {
                op: op.to_string(),
                tx,
            };
            st.pending.insert(id, pending);
            let line = format!("{}\n", json!({"id": id, "op": op, "args": &args}));
            if let Err(e) = sender.send(line) {
                st.pending.remove(&id);
                return Err(format!("cannot write to windows helper: {e}"));
            }
            break (id, rx);
        };
        let answer = match tokio::time::timeout(timeout, &mut rx).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err(DISPOSED.to_string()),
            Err(_) => self.timed_out(id, op, rx),
        };
        lock(&self.state).last_used = Some(Instant::now());
        answer
    }

    /// A call's timeout: a raced answer still wins; the third in a row kills the helper as hung.
    fn timed_out(&self, id: u64, op: &str, mut rx: oneshot::Receiver<OpResult>) -> OpResult {
        let text = format!("windows helper timeout ({op})");
        let kill = {
            let mut st = lock(&self.state);
            if st.pending.remove(&id).is_none() {
                drop(st);
                return rx.try_recv().unwrap_or(Err(text));
            }
            st.timeouts += 1;
            if st.timeouts < MAX_TIMEOUTS {
                return Err(text);
            }
            st.last_error = Some(HUNG.to_string());
            st.child.as_mut().map(|c| {
                c.hung = true;
                Arc::clone(&c.kill)
            })
        };
        self.log.warn("helper appears hung; restarting");
        if let Some(kill) = kill {
            kill.notify_one();
        }
        self.changed();
        Err(text)
    }

    /// Rejects what is pending, closes stdin, kills after 1 s; bounded to 2 s. Idempotent.
    pub(crate) async fn dispose(&self) {
        let (pending, child) = {
            let mut st = lock(&self.state);
            if st.disposed {
                return;
            }
            st.disposed = true;
            st.ready = false;
            st.handshake = None;
            let pending: Vec<Pending> = st.pending.drain().map(|(_, p)| p).collect();
            (pending, st.child.take())
        };
        for p in pending {
            let _ = p.tx.send(Err(DISPOSED.to_string()));
        }
        if let Some(mut child) = child {
            child.stdin = None;
            let mut exited = child.exited.clone();
            let step = Duration::from_secs(1);
            let wait = tokio::time::timeout(step, exited.wait_for(|e| *e));
            let done = wait.await.is_ok();
            if !done {
                child.kill.notify_one();
                let _ = tokio::time::timeout(step, exited.wait_for(|e| *e)).await;
            }
        }
        self.changed();
    }

    // ---- the process ---------------------------------------------------------------------

    /// One start in flight at a time; every caller waits for it.
    async fn ensure_started(&self, launch: &Launch) -> Result<(), String> {
        let mut rx = {
            let mut st = lock(&self.state);
            if st.ready && st.child.is_some() {
                return Ok(());
            }
            let existing = st.starting.clone();
            match existing {
                Some(rx) => rx,
                None => {
                    let Some(me) = self.me.upgrade() else {
                        return Err(DISPOSED.to_string());
                    };
                    let (tx, rx) = watch::channel(None);
                    st.starting = Some(rx.clone());
                    let launch = launch.clone();
                    tokio::spawn(async move {
                        let result = Arc::clone(&me).start(launch).await;
                        lock(&me.state).starting = None;
                        let _ = tx.send(Some(result));
                    });
                    rx
                }
            }
        };
        let settled = match rx.wait_for(Option::is_some).await {
            Ok(v) => (*v).clone(),
            Err(_) => None,
        };
        settled.unwrap_or_else(|| Err(DISPOSED.to_string()))
    }

    fn backoff_delay(&self) -> Duration {
        let st = lock(&self.state);
        if st.failures == 0 {
            return Duration::ZERO;
        }
        let exp = st.failures.saturating_sub(1).min(16);
        let wait = (self.timing.backoff_min_ms << exp).min(BACKOFF_MAX_MS);
        let since = st.last_failure.map(|t| t.elapsed()).unwrap_or_default();
        Duration::from_millis(wait).saturating_sub(since)
    }

    async fn start(self: Arc<Self>, launch: Launch) -> Result<(), String> {
        let wait = self.backoff_delay();
        if !wait.is_zero() {
            self.log
                .info(&format!("restarting helper in {} ms", wait.as_millis()));
            tokio::time::sleep(wait).await;
        }
        let disposed = lock(&self.state).disposed;
        if disposed {
            return Err(DISPOSED.to_string());
        }
        let t0 = Instant::now();
        let result = match self.spawn_process(&launch) {
            Err(e) => Err(e),
            Ok((handshake, os_pid)) => {
                match tokio::time::timeout(self.timing.start_timeout, handshake).await {
                    Ok(Ok(Ok(pid))) => Ok(pid.or(os_pid)),
                    Ok(Ok(Err(e))) => Err(e),
                    Ok(Err(_)) => Err("windows helper exited during startup".to_string()),
                    Err(_) => Err(format!(
                        "windows helper did not become ready within {} ms",
                        self.timing.start_timeout.as_millis()
                    )),
                }
            }
        };
        let pid = match result {
            Ok(pid) => pid,
            Err(e) => {
                let child = {
                    let mut st = lock(&self.state);
                    st.failures += 1;
                    st.last_failure = Some(Instant::now());
                    st.last_error = Some(e.clone());
                    st.handshake = None;
                    st.child.take()
                };
                if let Some(child) = child {
                    child.kill.notify_one();
                }
                self.changed();
                return Err(e);
            }
        };
        let (late, gen) = {
            let mut st = lock(&self.state);
            let gen = st.child.as_ref().map_or(0, |c| c.gen);
            if st.disposed {
                (Some(st.child.take()), gen)
            } else {
                st.ready = true;
                st.pid = pid;
                st.started_at = Some(Instant::now());
                st.last_used = Some(Instant::now());
                st.starts += 1;
                st.timeouts = 0;
                (None, gen)
            }
        };
        if let Some(child) = late {
            if let Some(child) = child {
                child.kill.notify_one();
            }
            return Err(DISPOSED.to_string());
        }
        let shown = pid.map_or_else(|| "null".to_string(), |p| p.to_string());
        let ms = t0.elapsed().as_millis();
        let text = format!("helper ready (pid {shown}, {ms} ms)");
        self.log.info(&text);
        self.changed();
        tokio::spawn(Arc::clone(&self).idle_watch(gen));
        Ok(())
    }

    /// Stops the helper of start `gen` once nothing used it for `timing.idle_stop`: its stdin
    /// closes (the helper exits on EOF; killed after 2 s). The next call starts it again.
    async fn idle_watch(self: Arc<Self>, gen: u64) {
        let idle = self.timing.idle_stop;
        let step = (idle / 4).clamp(Duration::from_millis(10), Duration::from_secs(30));
        loop {
            tokio::time::sleep(step).await;
            let stop = {
                let mut st = lock(&self.state);
                let current = st.child.as_ref().is_some_and(|c| c.gen == gen);
                if st.disposed || !current || !st.ready {
                    return;
                }
                let quiet = st.last_used.is_none_or(|t| t.elapsed() >= idle);
                if !quiet || !st.pending.is_empty() {
                    continue;
                }
                st.ready = false;
                st.pid = None;
                st.idle_stops += 1;
                st.child.as_mut().map(|c| {
                    c.stdin = None;
                    (c.exited.clone(), Arc::clone(&c.kill))
                })
            };
            let Some((mut exited, kill)) = stop else {
                return;
            };
            let secs = idle.as_secs();
            let text = format!("helper stopped after {secs} s unused; the next request starts it");
            self.log.info(&text);
            self.changed();
            let step = Duration::from_secs(2);
            if tokio::time::timeout(step, exited.wait_for(|e| *e))
                .await
                .is_err()
            {
                kill.notify_one();
            }
            return;
        }
    }

    /// Spawns the process and its reader, stderr, stdin and wait tasks; the receiver gets the
    /// handshake (the helper's pid, or the startup error).
    fn spawn_process(self: &Arc<Self>, launch: &Launch) -> Result<Spawned, String> {
        let mut std_cmd = std::process::Command::new(&launch.program);
        std_cmd
            .args(&launch.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in &launch.envs {
            std_cmd.env(k, v);
        }
        hide_window(&mut std_cmd);
        let mut cmd = tokio::process::Command::from(std_cmd);
        cmd.kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot start windows helper: {e}"))?;
        if let Err(e) = assign_job(&child) {
            let text = format!("could not tie the helper to the app: {e}");
            self.log.warn(&text);
        }
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (Some(stdin), Some(stdout), Some(stderr)) = pipes else {
            let _ = child.start_kill();
            return Err("cannot start windows helper: no pipes".to_string());
        };
        let os_pid = child.id();
        let (hs_tx, hs_rx) = oneshot::channel();
        let (in_tx, in_rx) = mpsc::unbounded_channel::<String>();
        let kill = Arc::new(Notify::new());
        let (exit_tx, exit_rx) = watch::channel(false);
        let gen = {
            let mut st = lock(&self.state);
            st.gen += 1;
            let gen = st.gen;
            st.handshake = Some((gen, hs_tx));
            st.stderr_tail.clear();
            st.child = Some(Child {
                gen,
                stdin: Some(in_tx),
                kill: Arc::clone(&kill),
                exited: exit_rx,
                hung: false,
            });
            gen
        };
        tokio::spawn(write_loop(stdin, in_rx));
        let me = Arc::clone(self);
        let out = tokio::spawn(pump_lines(
            stdout,
            MAX_LINE,
            move |line| me.on_line(gen, &line),
            Some(Arc::clone(self)),
        ));
        let me = Arc::clone(self);
        let err = tokio::spawn(pump_lines(
            stderr,
            MAX_STDERR_LINE,
            move |line| me.on_stderr(&line),
            None,
        ));
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let status = tokio::select! {
                status = child.wait() => status,
                () = kill.notified() => {
                    let _ = child.start_kill();
                    child.wait().await
                }
            };
            // What the helper printed before it ended (its `fatal`, the stderr tail) is read
            // first; bounded, as a grandchild may keep the pipes open.
            drain(out).await;
            drain(err).await;
            me.on_exit(gen, &exit_text(&status));
            let _ = exit_tx.send(true);
        });
        Ok((hs_rx, os_pid))
    }

    /// One stdout line: BOM and blanks stripped; noise and invalid JSON go to DEBUG.
    fn on_line(&self, gen: u64, raw: &str) {
        let text = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
        let line = js_trim(text);
        if line.is_empty() {
            return;
        }
        if !line.starts_with('{') {
            self.log.debug(js_slice(line, 300));
            return;
        }
        let scrubbed = tp_ipc::frame::scrub_lone_surrogates(line);
        let msg = match serde_json::from_str::<Value>(&scrubbed) {
            Ok(msg) if msg.is_object() => msg,
            Ok(_) => return,
            Err(_) => {
                let shown = js_slice(line, 200);
                self.log.debug(&format!("unparsable line: {shown}"));
                return;
            }
        };
        self.on_message(gen, &msg);
    }

    fn on_message(&self, gen: u64, msg: &Value) {
        let fatal = msg.get("fatal").and_then(Value::as_str);
        if msg.get("ready") == Some(&Value::Bool(true)) || fatal.is_some() {
            let handshake = {
                let mut st = lock(&self.state);
                let mine = st.handshake.as_ref().is_some_and(|(g, _)| *g == gen);
                if mine {
                    st.handshake.take()
                } else {
                    None
                }
            };
            if let Some((_, tx)) = handshake {
                let result = match fatal {
                    Some(f) => Err(format!("windows helper failed to start: {f}")),
                    None => Ok(msg
                        .get("pid")
                        .and_then(Value::as_u64)
                        .and_then(|p| u32::try_from(p).ok())),
                };
                let _ = tx.send(result);
            }
            return;
        }
        let id = match msg.get("id") {
            None | Some(Value::Null) => {
                let e = msg.get("e").and_then(Value::as_str).unwrap_or_default();
                let text = format!("the helper refused a request: {e}");
                self.log.debug(&text);
                return;
            }
            Some(id) => id.as_u64(),
        };
        let entry = {
            let mut st = lock(&self.state);
            let entry = id.and_then(|id| st.pending.remove(&id));
            if entry.is_some() {
                st.timeouts = 0;
            }
            entry
        };
        // A late answer to a request that already timed out is dropped.
        let Some(entry) = entry else {
            return;
        };
        let answer = if truthy(msg.get("ok")) {
            Ok(msg.get("r").cloned().unwrap_or(Value::Null))
        } else {
            match msg.get("e").and_then(Value::as_str) {
                Some(e) if !e.is_empty() => Err(e.to_string()),
                _ => Err(format!("helper op {} failed", entry.op)),
            }
        };
        let _ = entry.tx.send(answer);
    }

    fn on_stderr(&self, raw: &str) {
        let line = js_trim(raw);
        if line.is_empty() {
            return;
        }
        {
            let mut st = lock(&self.state);
            st.stderr_tail.push_back(line.to_string());
            while st.stderr_tail.len() > 10 {
                st.stderr_tail.pop_front();
            }
        }
        self.log.warn(&format!("stderr: {}", js_slice(line, 500)));
    }

    fn on_overflow(&self) {
        self.log.warn("discarding oversized output line");
    }

    /// The process of start `gen` ended.
    fn on_exit(&self, gen: u64, code: &str) {
        let (handshake, pending, crashed, tail, changed) = {
            let mut st = lock(&self.state);
            let mine = st.handshake.as_ref().is_some_and(|(g, _)| *g == gen);
            let handshake = if mine { st.handshake.take() } else { None };
            let skip = st.stderr_tail.len().saturating_sub(3);
            let tail = st.stderr_tail.iter().skip(skip);
            let last: Vec<&str> = tail.map(String::as_str).collect();
            let tail = if last.is_empty() {
                String::new()
            } else {
                format!(" — {}", last.join(" | "))
            };
            let current = st.child.as_ref().is_some_and(|c| c.gen == gen);
            let mut pending = Vec::new();
            let mut crashed = false;
            if current {
                let hung = st.child.take().is_some_and(|c| c.hung);
                let was_ready = st.ready;
                st.ready = false;
                st.pid = None;
                pending = st.pending.drain().map(|(_, p)| p).collect();
                if was_ready && !st.disposed {
                    let stable = st.started_at.is_some_and(|t| t.elapsed() >= STABLE_RUN);
                    if stable {
                        st.failures = 0;
                    }
                    st.failures += 1;
                    st.last_failure = Some(Instant::now());
                    if !hung {
                        st.last_error = Some(format!("helper exited (code {code})"));
                    }
                    crashed = true;
                }
            }
            (handshake, pending, crashed, tail, current)
        };
        if let Some((_, tx)) = handshake {
            let text = format!("windows helper exited during startup (code {code}){tail}");
            let _ = tx.send(Err(text));
        }
        for p in pending {
            let text = format!("windows helper exited (code {code})");
            let _ = p.tx.send(Err(text));
        }
        if crashed {
            let text = format!("helper exited (code {code}); will restart on next request");
            self.log.warn(&text);
        }
        if changed {
            self.changed();
        }
    }
}

#[cfg(windows)]
fn native_backend(dir: Option<PathBuf>) -> Backend {
    match dir {
        Some(dir) => Backend::Process(Launch::powershell(&dir)),
        None => Backend::Unavailable(NO_HELPER_DIR),
    }
}

#[cfg(not(windows))]
fn native_backend(_dir: Option<PathBuf>) -> Backend {
    Backend::Unavailable(NOT_WINDOWS)
}

/// No console window for a child (`CREATE_NO_WINDOW`).
#[cfg(windows)]
pub(crate) fn hide_window(cmd: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
pub(crate) fn hide_window(_cmd: &mut std::process::Command) {}

/// The helper never outlives the host (helperjob.rs).
#[cfg(windows)]
fn assign_job(child: &tokio::process::Child) -> Result<(), String> {
    match child.raw_handle() {
        Some(handle) => crate::helperjob::assign(handle),
        None => Ok(()),
    }
}

#[cfg(not(windows))]
fn assign_job(_child: &tokio::process::Child) -> Result<(), String> {
    Ok(())
}

/// `code ?? signal` as Node prints it.
fn exit_text(status: &std::io::Result<std::process::ExitStatus>) -> String {
    match status {
        Ok(s) => match s.code() {
            Some(code) => code.to_string(),
            None => signal_text(s),
        },
        Err(_) => "null".to_string(),
    }
}

#[cfg(unix)]
fn signal_text(s: &std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match s.signal() {
        Some(9) => "SIGKILL".to_string(),
        Some(15) => "SIGTERM".to_string(),
        Some(n) => format!("SIG{n}"),
        None => "null".to_string(),
    }
}

#[cfg(not(unix))]
fn signal_text(_s: &std::process::ExitStatus) -> String {
    "null".to_string()
}

/// Waits (1 s at most) for a reader task to finish.
async fn drain(task: JoinHandle<()>) {
    let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
}

async fn write_loop(
    mut stdin: tokio::process::ChildStdin,
    mut rx: mpsc::UnboundedReceiver<String>,
) {
    while let Some(line) = rx.recv().await {
        if stdin.write_all(line.as_bytes()).await.is_err() {
            return;
        }
        if stdin.flush().await.is_err() {
            return;
        }
    }
    let _ = stdin.shutdown().await;
}

/// Splits a pipe into `\n` lines (lossy UTF-8); a partial line longer than `cap` bytes is
/// dropped up to its end (`overflow` is told). A last line without `\n` is ignored, as Node does.
async fn pump_lines<R, F>(mut pipe: R, cap: usize, mut on_line: F, overflow: Option<Arc<Helper>>)
where
    R: AsyncRead + Unpin,
    F: FnMut(String),
{
    let mut buf = vec![0u8; 64 * 1024];
    let mut pending: Vec<u8> = Vec::new();
    let mut discarding = false;
    loop {
        let n = match pipe.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        let mut chunk = &buf[..n];
        while let Some(at) = chunk.iter().position(|b| *b == b'\n') {
            if discarding {
                discarding = false;
            } else {
                pending.extend_from_slice(&chunk[..at]);
                on_line(String::from_utf8_lossy(&pending).into_owned());
            }
            pending.clear();
            chunk = &chunk[at + 1..];
        }
        if !discarding {
            pending.extend_from_slice(chunk);
            if pending.len() > cap {
                pending.clear();
                discarding = true;
                if let Some(helper) = &overflow {
                    helper.on_overflow();
                }
            }
        }
    }
}

// ---- dry run -----------------------------------------------------------------------------

/// `TERMPOCKET_DRYRUN_INPUT=1` (or the legacy `VSCONTROL_DRYRUN_INPUT=1`), or demo mode: read at
/// call time.
fn dry_run_env() -> bool {
    let on = |k: &str| std::env::var(k).is_ok_and(|v| v == "1");
    on("TERMPOCKET_DRYRUN_INPUT") || on("VSCONTROL_DRYRUN_INPUT") || is_demo()
}

/// The dry-run recorder (winhelper.js:69-90): what input, power, clip.set, sys.open and
/// proc.kill would have done, logged `[dryrun] <method> <json ≤ 300 chars>` and kept (the last
/// 1000).
pub(crate) struct DryRun {
    log: Log,
    entries: Mutex<VecDeque<Value>>,
    /// 0: the environment decides; 1: off; 2: on (unit tests).
    forced: AtomicU8,
}

impl DryRun {
    pub(crate) fn new(log: &Log) -> DryRun {
        DryRun {
            log: log.scope("dryrun"),
            entries: Mutex::new(VecDeque::new()),
            forced: AtomicU8::new(0),
        }
    }

    /// Dry run is on.
    pub(crate) fn active(&self) -> bool {
        match self.forced.load(Ordering::SeqCst) {
            1 => false,
            2 => true,
            _ => dry_run_env(),
        }
    }

    /// Records `{method, params, resolved, at}` and logs the resolved action.
    pub(crate) fn record(&self, method: &str, params: &Value, resolved: &OValue) {
        let entry = json!({"method": method, "params": params,
            "resolved": jsonfile::to_value(resolved), "at": now_ms()});
        {
            let mut entries = lock(&self.entries);
            entries.push_back(entry);
            while entries.len() > DRY_RUN_MAX {
                entries.pop_front();
            }
        }
        let text = compact(resolved);
        let shown = if js_len(&text) > 300 {
            format!("{}…", js_slice(&text, 300))
        } else {
            text
        };
        self.log.info(&format!("{method} {shown}"));
    }

    #[cfg(test)]
    pub(crate) fn force(&self, on: bool) {
        self.forced.store(if on { 2 } else { 1 }, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn entries(&self) -> Vec<Value> {
        lock(&self.entries).iter().cloned().collect()
    }
}

// ---- the scripted fake helper (`--fake-helper`, unit tests) -------------------------------

/// Runs this process as a scripted winhelper on stdin/stdout (m67 §11.6): the handshake (after
/// `start_delay_ms`; `{"fatal"}` instead when `fatal` is given), plausible answers to every op
/// the methods use (a 1920×1080 + 1920×1080 desktop, a tiny JPEG), and the script ops of the
/// tests: `fake.echo` (answers its args), `fake.delay {ms, r}` (answers later: out of order),
/// `fake.never`, `fake.fail {e}`, `fake.stderr {text}`, `fake.noise`, `fake.exit {code}`.
/// Returns the exit code (0 on stdin EOF).
#[cfg(any(test, feature = "test-knobs"))]
pub fn run_fake_helper(start_delay_ms: Option<u64>, fatal: Option<String>) -> i32 {
    use std::io::BufRead;
    if let Some(ms) = start_delay_ms {
        std::thread::sleep(Duration::from_millis(ms));
    }
    fake_out("\u{FEFF}Windows PowerShell (fake helper)");
    if let Some(text) = fatal {
        fake_out(&json!({"fatal": text}).to_string());
        return 1;
    }
    fake_out(&json!({"ready": true, "pid": std::process::id(), "version": 1}).to_string());
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            return 0;
        };
        let Ok(req) = serde_json::from_str::<Value>(line.trim()) else {
            fake_out(&json!({"id": null, "ok": false, "e": "bad request"}).to_string());
            continue;
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let op = req.get("op").and_then(Value::as_str).unwrap_or_default();
        let args = req.get("args").cloned().unwrap_or_else(|| json!({}));
        match op {
            "fake.never" => {}
            "fake.exit" => {
                let code = args.get("code").and_then(Value::as_i64).unwrap_or(3);
                return i32::try_from(code).unwrap_or(3);
            }
            "fake.delay" => {
                let ms = args.get("ms").and_then(Value::as_u64).unwrap_or(100);
                let r = args.get("r").cloned().unwrap_or(Value::Null);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(ms));
                    fake_out(&json!({"id": id, "ok": true, "r": r}).to_string());
                });
            }
            _ => {
                let answer = match fake_op(op, &args) {
                    Ok(r) => json!({"id": id, "ok": true, "r": r}),
                    Err(e) => json!({"id": id, "ok": false, "e": e}),
                };
                fake_out(&answer.to_string());
            }
        }
    }
    0
}

#[cfg(any(test, feature = "test-knobs"))]
fn fake_out(line: &str) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(format!("{line}\n").as_bytes());
    let _ = out.flush();
}

#[cfg(any(test, feature = "test-knobs"))]
fn fake_op(op: &str, a: &Value) -> OpResult {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;
    const HASH: &str = "fake0000000000a1";
    let pointer = json!({"x": 0.5, "y": 0.25, "visible": true});
    match op {
        "ping" => Ok(json!({"pong": true})),
        "monitors" => Ok(json!([
            {"index": 0, "name": "\\\\.\\DISPLAY1", "x": 0, "y": 0, "width": 1920, "height": 1080,
                "primary": true},
            {"index": 1, "name": "\\\\.\\DISPLAY2", "x": 1920, "y": 0, "width": 1920,
                "height": 1080, "primary": false}
        ])),
        "grab" => {
            let monitor = a.get("monitor").and_then(Value::as_i64).unwrap_or(0);
            let mut r = json!({"monitor": monitor, "x": 0, "y": 0, "srcWidth": 1920,
                "srcHeight": 1080, "width": 1280, "height": 720, "hash": HASH,
                "pointer": pointer, "ms": {"cap": 1, "hash": 0}});
            if a.get("lastHash").and_then(Value::as_str) == Some(HASH) {
                r["unchanged"] = Value::Bool(true);
            } else {
                r["unchanged"] = Value::Bool(false);
                r["data"] = Value::String(STANDARD.encode([0xff, 0xd8, 0xff, 0xd9]));
            }
            Ok(r)
        }
        "cursor" => {
            let monitor = a.get("monitor").and_then(Value::as_i64).unwrap_or(0);
            Ok(json!({"monitor": monitor, "pointer": pointer}))
        }
        "battery" => Ok(json!({"percent": 50, "charging": false})),
        "procs" => Ok(json!([
            {"pid": 100, "name": "fake", "mem": 1_048_576, "cpuSec": 1.5, "title": "Fake"},
            {"pid": 101, "name": "Other", "mem": 2_097_152, "cpuSec": 0.25, "title": ""}
        ])),
        "clipGet" => Ok(json!({"hasText": true, "text": "fake clip",
            "formats": ["UnicodeText", "Text"]})),
        "clipSet" | "mouse" | "key" | "keyraw" | "release" => Ok(Value::Bool(true)),
        "text" | "open" | "kill" | "suspend" => Ok(Value::Bool(true)),
        "fake.echo" => Ok(a.clone()),
        "fake.fail" => Err(str_arg(a, "e", "").to_string()),
        "fake.stderr" => {
            use std::io::Write;
            let text = str_arg(a, "text", "stderr line");
            let mut err = std::io::stderr().lock();
            let _ = err.write_all(format!("{text}\n").as_bytes());
            let _ = err.flush();
            Ok(Value::Bool(true))
        }
        "fake.noise" => {
            fake_out("\u{FEFF}some banner text");
            fake_out("{not json");
            fake_out("   ");
            Ok(Value::Bool(true))
        }
        other => Err(format!("unknown op: {other}")),
    }
}

/// A string argument of a fake op.
#[cfg(any(test, feature = "test-knobs"))]
fn str_arg<'a>(a: &'a Value, key: &str, def: &'a str) -> &'a str {
    a.get(key).and_then(Value::as_str).unwrap_or(def)
}

#[cfg(test)]
mod tests {
    use super::*;

    type Lines = Arc<Mutex<Vec<String>>>;

    fn logger() -> (Log, Lines) {
        let lines: Lines = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&lines);
        let sink = move |l: &str| seen.lock().unwrap().push(l.to_string());
        (Log::with_debug(Arc::new(sink), true), lines)
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// This test binary again, running only [`fake_helper_child`] as the helper.
    fn fake_launch(delay_ms: Option<u64>, fatal: Option<&str>) -> Launch {
        let mut envs = vec![(OsString::from("TP_DOOR_FAKE_HELPER"), OsString::from("1"))];
        if let Some(ms) = delay_ms {
            envs.push(("TP_DOOR_FAKE_DELAY_MS".into(), ms.to_string().into()));
        }
        if let Some(text) = fatal {
            envs.push(("TP_DOOR_FAKE_FATAL".into(), text.into()));
        }
        let args = ["--exact", "helper::tests::fake_helper_child", "--nocapture"];
        let mut args: Vec<OsString> = args.iter().map(OsString::from).collect();
        args.extend(["--test-threads=1".into(), "-q".into()]);
        Launch {
            program: std::env::current_exe().unwrap(),
            args,
            envs,
        }
    }

    fn fake(delay_ms: Option<u64>, fatal: Option<&str>, timing: Timing) -> (Arc<Helper>, Lines) {
        let (log, lines) = logger();
        let launch = fake_launch(delay_ms, fatal);
        (Helper::build(Backend::Process(launch), log, timing), lines)
    }

    fn quick() -> Timing {
        Timing {
            start_timeout: Duration::from_secs(30),
            backoff_min_ms: 50,
            ..Timing::default()
        }
    }

    /// Until the helper's exit was handled.
    async fn stopped(h: &Helper) {
        for _ in 0..250 {
            if h.status()["running"] == false {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the helper did not stop");
    }

    const T: Duration = Duration::from_secs(10);

    async fn ok(h: &Helper, op: &str, args: Value) -> Value {
        h.call(op, args, T).await.unwrap()
    }

    async fn err(h: &Helper, op: &str, args: Value, t: Duration) -> String {
        h.call(op, args, t).await.unwrap_err()
    }

    /// A logged line contains `part`.
    fn has(lines: &[String], part: &str) -> bool {
        lines.iter().any(|l| l.contains(part))
    }

    /// A logged line ends with `end`.
    fn ends(lines: &[String], end: &str) -> bool {
        lines.iter().any(|l| l.ends_with(end))
    }

    /// The child side: runs only when the helper tests start this binary as the fake helper.
    #[test]
    fn fake_helper_child() {
        if std::env::var_os("TP_DOOR_FAKE_HELPER").is_none() {
            return;
        }
        let delay = std::env::var("TP_DOOR_FAKE_DELAY_MS").ok();
        let delay = delay.and_then(|v| v.parse::<u64>().ok());
        let fatal = std::env::var("TP_DOOR_FAKE_FATAL").ok();
        let code = run_fake_helper(delay, fatal);
        assert_eq!(code, 0, "the fake helper ends with code {code}");
    }

    #[test]
    fn handshake_and_out_of_order_answers() {
        let (h, lines) = fake(None, None, quick());
        rt().block_on(async {
            assert_eq!(h.status()["running"], false, "lazy: nothing started yet");
            let slow = h.call("fake.delay", json!({"ms": 600, "r": "slow"}), T);
            let fast = async {
                // Behind the slow one on the wire, answered first.
                tokio::time::sleep(Duration::from_millis(50)).await;
                let r = h.call("fake.echo", json!({"n": 1}), T).await;
                (r, Instant::now())
            };
            let (slow, (fast, fast_at)) = tokio::join!(slow, fast);
            assert_eq!(slow.unwrap(), json!("slow"));
            assert_eq!(fast.unwrap(), json!({"n": 1}));
            let waited = fast_at.elapsed() > Duration::from_millis(200);
            assert!(waited, "the echo came back first");
            let status = h.status();
            assert_eq!(status["running"], true);
            assert_eq!(status["restarts"], 0);
            assert!(status["pid"].as_u64().is_some());
            assert_eq!(h.pid().map(u64::from), status["pid"].as_u64());
            // Noise, BOM and invalid JSON are skipped; failures carry the helper's text.
            assert_eq!(ok(&h, "fake.noise", json!({})).await, true);
            let e = err(&h, "fake.fail", json!({"e": "nope"}), T).await;
            assert_eq!(e, "nope");
            let e = err(&h, "fake.fail", json!({"e": ""}), T).await;
            assert_eq!(e, "helper op fake.fail failed");
            let e = err(&h, "", json!({}), T).await;
            assert_eq!(e, "helper op must be a non-empty string");
            h.dispose().await;
        });
        let lines = lines.lock().unwrap().clone();
        assert!(has(&lines, "[winhelper] helper ready (pid "));
        assert!(has(&lines, "[winhelper] unparsable line: {not json"));
        assert!(has(&lines, "[winhelper] some banner text"));
    }

    #[test]
    fn timeouts_late_answers_and_the_hang_kill() {
        let timing = Timing {
            start_timeout: Duration::from_secs(30),
            backoff_min_ms: 400,
            ..Timing::default()
        };
        let (h, lines) = fake(None, None, timing);
        rt().block_on(async {
            let short = Duration::from_millis(150);
            // A late answer (after its timeout) is dropped; the next call is fine.
            let e = err(&h, "fake.delay", json!({"ms": 400, "r": 1}), short).await;
            assert_eq!(e, "windows helper timeout (fake.delay)");
            tokio::time::sleep(Duration::from_millis(400)).await;
            assert_eq!(ok(&h, "ping", json!({})).await, json!({"pong": true}));
            // Three timeouts in a row: killed as hung, restarted on the next call.
            for _ in 0..3 {
                let e = err(&h, "fake.never", json!({}), short).await;
                assert_eq!(e, "windows helper timeout (fake.never)");
            }
            assert_eq!(h.status()["lastError"], HUNG);
            stopped(&h).await;
            assert_eq!(ok(&h, "ping", json!({})).await, json!({"pong": true}));
            let status = h.status();
            assert_eq!(status["restarts"], 1);
            assert_eq!(status["lastError"], HUNG, "the hung kill keeps its reason");
            h.dispose().await;
        });
        let lines = lines.lock().unwrap().clone();
        assert!(ends(&lines, "[winhelper] helper appears hung; restarting"));
        assert!(has(&lines, "[winhelper] restarting helper in "));
    }

    #[test]
    fn a_crash_rejects_pending_calls_and_keeps_the_stderr_tail() {
        let (h, lines) = fake(None, None, quick());
        rt().block_on(async {
            let stderr = json!({"text": "first problem"});
            assert_eq!(ok(&h, "fake.stderr", stderr).await, true);
            let never = h.call("fake.never", json!({}), T);
            let exit = async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                h.call("fake.exit", json!({"code": 7}), T).await
            };
            let (never, exit) = tokio::join!(never, exit);
            let never = never.unwrap_err();
            assert!(never.starts_with("windows helper exited (code "), "{never}");
            assert_eq!(exit.unwrap_err(), never);
            let status = h.status();
            assert_eq!(status["running"], false);
            let last = status["lastError"].as_str().unwrap().to_string();
            assert!(last.starts_with("helper exited (code "), "{last}");
            // Restarted on the next request, after the backoff.
            assert_eq!(ok(&h, "ping", json!({})).await, json!({"pong": true}));
            assert_eq!(h.status()["restarts"], 1);
            h.dispose().await;
        });
        let lines = lines.lock().unwrap().clone();
        assert!(has(&lines, "[winhelper] stderr: first problem"));
        let restart = "; will restart on next request";
        let crashed = |l: &String| l.contains("helper exited (code ") && l.ends_with(restart);
        assert!(lines.iter().any(crashed));
    }

    #[test]
    fn failed_starts() {
        let (h, _lines) = fake(None, Some("no compiler"), quick());
        rt().block_on(async {
            let e = h.call("ping", json!({}), T).await.unwrap_err();
            assert_eq!(e, "windows helper failed to start: no compiler");
            assert_eq!(h.status()["lastError"], e.as_str());
            assert_eq!(h.status()["running"], false);
            h.dispose().await;
        });
        let slow = Timing {
            start_timeout: Duration::from_millis(300),
            backoff_min_ms: 50,
            ..Timing::default()
        };
        let (h, _lines) = fake(Some(5000), None, slow);
        rt().block_on(async {
            let e = h.call("ping", json!({}), T).await.unwrap_err();
            assert_eq!(e, "windows helper did not become ready within 300 ms");
            h.dispose().await;
        });
        let missing = Launch {
            program: PathBuf::from("tp-door-no-such-helper-program"),
            args: Vec::new(),
            envs: Vec::new(),
        };
        let (log, _) = logger();
        let h = Helper::build(Backend::Process(missing), log, quick());
        rt().block_on(async {
            let e = h.call("ping", json!({}), T).await.unwrap_err();
            assert!(e.starts_with("cannot start windows helper: "), "{e}");
        });
    }

    #[test]
    fn dispose_is_bounded_and_final() {
        let (h, _lines) = fake(None, None, quick());
        rt().block_on(async {
            assert_eq!(ok(&h, "ping", json!({})).await, json!({"pong": true}));
            let pending = h.call("fake.never", json!({}), T);
            let dispose = async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let t0 = Instant::now();
                h.dispose().await;
                t0.elapsed()
            };
            let (pending, took) = tokio::join!(pending, dispose);
            assert_eq!(pending.unwrap_err(), DISPOSED);
            assert!(took < Duration::from_millis(2500), "{took:?}");
            assert_eq!(h.call("ping", json!({}), T).await.unwrap_err(), DISPOSED);
            assert_eq!(h.status()["running"], false);
            h.dispose().await;
        });
    }

    #[test]
    fn stand_ins_and_the_dry_run_log() {
        let (log, lines) = logger();
        let h = Helper::build(Backend::Unavailable("not here"), log.clone(), quick());
        let r = rt().block_on(h.call("ping", json!({}), T));
        assert_eq!(r.unwrap_err(), "not here");
        let want = json!({"running": false, "pid": null, "restarts": 0,
            "lastError": "windows helper not available"});
        assert_eq!(h.status(), want);
        assert_eq!(h.pid(), None);
        let demo = Helper::build(Backend::Demo(DemoHelper::new(None)), log.clone(), quick());
        assert_eq!(demo.status()["demo"], true);
        let r = rt().block_on(demo.call("battery", json!({}), T)).unwrap();
        assert_eq!(r, json!({"percent": 84, "charging": true}));
        let dry = DryRun::new(&log);
        dry.force(true);
        assert!(dry.active());
        let long = "x".repeat(400);
        let resolved = crate::params::obj(vec![("text", crate::params::ostr(&long))]);
        dry.record("input.text", &json!({"text": long}), &resolved);
        let entries = dry.entries();
        assert_eq!(entries[0]["method"], "input.text");
        assert_eq!(entries[0]["resolved"]["text"], long.as_str());
        let lines = lines.lock().unwrap().clone();
        let shown = format!("{{\"text\":\"{}…", "x".repeat(291));
        assert!(ends(&lines, &format!("[dryrun] input.text {shown}")));
        dry.force(false);
        assert!(!dry.active());
    }

    /// Unused for `idle_stop`, the helper stops: no crash (no backoff, no restart in the status,
    /// no lastError); the next call starts a new one.
    #[test]
    fn an_unused_helper_stops_and_starts_again() {
        let timing = Timing {
            idle_stop: Duration::from_millis(300),
            ..quick()
        };
        let (h, lines) = fake(None, None, timing);
        rt().block_on(async {
            assert_eq!(ok(&h, "ping", json!({})).await, json!({"pong": true}));
            let first = h.pid();
            assert!(first.is_some());
            stopped(&h).await;
            let said = has(&lines.lock().unwrap(), "unused; the next request starts it");
            assert!(said, "{:?}", lines.lock().unwrap());
            assert_eq!(ok(&h, "ping", json!({})).await, json!({"pong": true}));
            assert_ne!(h.pid(), first, "a new helper");
            let status = h.status();
            assert_eq!(status["running"], true);
            assert_eq!(status["restarts"], 0, "an idle stop is no restart");
            assert_eq!(status["lastError"], Value::Null);
            h.dispose().await;
        });
    }

    /// The script path PowerShell gets has no `\\?\` prefix (Tauri's resource folder has one).
    #[cfg(windows)]
    #[test]
    fn the_script_path_is_plain() {
        let verbatim = std::path::Path::new(r"\\?\C:\Program Files\TermPocket\helper");
        let launch = Launch::powershell(verbatim);
        let script = launch.args.last().unwrap();
        assert_eq!(script, r"C:\Program Files\TermPocket\helper\winhelper.ps1");
        let plain = Launch::powershell(std::path::Path::new(r"D:\Apps\TermPocket\helper"));
        assert_eq!(
            plain.args.last().unwrap(),
            r"D:\Apps\TermPocket\helper\winhelper.ps1"
        );
    }

    /// The real helper (PowerShell compiling winhelper.cs) starts from a `\\?\` folder, the form
    /// the window app gets from Tauri (std's canonicalize gives the same form).
    #[cfg(windows)]
    #[test]
    fn the_real_helper_starts_from_a_verbatim_folder() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("helper");
        let dir = std::fs::canonicalize(src).unwrap();
        assert!(
            dir.to_string_lossy().starts_with(r"\\?\"),
            "{}",
            dir.display()
        );
        let (log, lines) = logger();
        let h = Helper::build(native_backend(Some(dir)), log, Timing::default());
        rt().block_on(async {
            let r = h.call("ping", json!({}), Duration::from_secs(60)).await;
            let pong = r.as_ref().is_ok_and(|v| v["pong"] == true);
            assert!(pong, "{r:?} {:?}", lines.lock().unwrap());
            h.dispose().await;
        });
    }
}
