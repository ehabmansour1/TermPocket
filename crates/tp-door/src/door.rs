//! The door (m67 §2.3, §2.6, §5): its runtime, the API the host calls and task supervision. The
//! door is the front door (M7; the M6 Proxy mode and its door pipe went in WP7 Phase C); the
//! front door itself is managed.rs, this file starts it and routes the API to it.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

use crate::helper::Helper;
use crate::input::Input;
use crate::lines;
use crate::log::Log;
use crate::managed::{self, Serve, ServeSetup};
use crate::relay::Timings;
use crate::screen::Screen;
use crate::syncnet::SyncNet;
use crate::system::System;
use crate::tls;
use crate::util::{lock, panic_message};

/// One managed line (D10), compact JSON without the newline; never called with a lock held.
pub type LineFn = Arc<dyn Fn(&str) + Send + Sync>;
/// One formatted log line (D22).
pub type LogFn = tp_services::LogFn;

/// How to start the door.
pub struct DoorConfig {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    /// The app version (display only).
    pub version: String,
    pub services: tp_services::Services,
    /// `resource_dir()/web` (the PWA).
    pub web_root: Option<PathBuf>,
    /// Windows: `resource_dir()/helper` (M6b).
    pub helper_dir: Option<PathBuf>,
    /// Tests only (agent/demo).
    pub demo_dir: Option<PathBuf>,
    pub on_line: LineFn,
    pub log: LogFn,
    pub host_pid: u32,
    #[cfg(feature = "test-knobs")]
    pub knobs: Knobs,
}

/// Test knobs (m67 §11.6), only with the `test-knobs` feature.
#[cfg(feature = "test-knobs")]
#[derive(Debug, Clone, Default)]
pub struct Knobs {
    /// `--test`: stdin `test.clock` lines are honoured (M7).
    pub test: bool,
    /// `--test-extra-root PEM`: an extra trust anchor for a TLS test relay.
    pub extra_root: Option<PathBuf>,
    /// `--test-relay-retry-ms N`.
    pub relay_retry_ms: Option<u64>,
    /// `--test-sync-retry-ms N`.
    pub sync_retry_ms: Option<u64>,
    /// `--fake-helper`: the helper is this binary's scripted fake (`--as-fake-helper`).
    pub fake_helper: bool,
    /// `--test-helper-start-delay-ms N`: the fake helper (implied) answers its handshake this late.
    pub helper_start_delay_ms: Option<u64>,
    /// Serve: `--test-auth-timeout-ms N`.
    pub auth_timeout_ms: Option<u64>,
    /// Serve: `--test-rate-limit max,windowMs`.
    pub rate_limit: Option<(u32, u64)>,
    /// Serve: `--test-web-root DIR` (replaces `web_root`).
    pub web_root: Option<PathBuf>,
    /// Serve: `--test-vsc-call-timeout-ms N`.
    pub vsc_call_timeout_ms: Option<u64>,
    /// Serve: `--test-pair-approval-ms N`.
    pub pair_approval_ms: Option<u64>,
    /// Serve: `--test-echo` (the `/__echo` endpoint, Autobahn).
    pub test_echo: bool,
}

/// A door method's error: `{e, code?, data?}` on the wire (`code` only when `^E_[A-Z_]+$`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DoorError {
    pub code: Option<&'static str>,
    pub message: String,
    pub data: Option<Value>,
}

pub(crate) type Reply = Result<Value, DoorError>;
/// A door call under way (its order among one client's input calls is already reserved).
pub(crate) type ReplyFuture = Pin<Box<dyn Future<Output = Reply> + Send + 'static>>;

/// Who calls: a client of the front door (clients.rs `caller`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Caller {
    pub client: String,
    #[allow(dead_code)] // M7
    pub via: String,
    #[allow(dead_code)] // M7
    pub name: String,
    pub device: String,
    pub local: bool,
    pub device_id: String,
    pub kind: String,
}

/// `unknown method: <m>`.
pub(crate) fn unknown(m: &str) -> DoorError {
    DoorError {
        code: None,
        message: format!("unknown method: {m}"),
        data: None,
    }
}

/// Aborts the task when dropped (a supervisor that is itself aborted takes its task along).
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Runs a long-lived task and restarts it after a panic (review RC5): `ERROR [door] <name>
/// crashed: <message>; restarting`, after 1 s doubling to 30 s (reset after 60 s alive). Ends when
/// the task returns or is cancelled. Call it inside a tokio runtime.
pub(crate) fn supervise<F, Fut>(name: &'static str, log: &Log, factory: F) -> JoinHandle<()>
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let log = log.root().scope("door");
    tokio::spawn(async move {
        let mut backoff = 1000u64;
        loop {
            let started = tokio::time::Instant::now();
            let mut task = AbortOnDrop(tokio::spawn(factory()));
            let result = (&mut task.0).await;
            let e = match result {
                Ok(()) => return,
                Err(e) => e,
            };
            if !e.is_panic() {
                return;
            }
            let payload = e.into_panic();
            let why = panic_message(&*payload);
            log.error(&format!("{name} crashed: {why}; restarting"));
            if started.elapsed() >= Duration::from_secs(60) {
                backoff = 1000;
            }
            tokio::time::sleep(Duration::from_millis(backoff)).await;
            backoff = backoff.saturating_mul(2).min(30_000);
        }
    })
}

/// The helper part (M6b): the windows helper and the methods it serves. Built with the front
/// door (managed.rs); the helper process starts with the first call that needs it.
pub(crate) struct HelperPart {
    pub(crate) helper: Arc<Helper>,
    pub(crate) input: Arc<Input>,
    pub(crate) screen: Arc<Screen>,
    pub(crate) system: System,
}

#[cfg(feature = "test-knobs")]
pub(crate) fn fake_helper(launch: crate::helper::Launch, log: &Log) -> Arc<Helper> {
    Helper::with_launch(launch, log.clone())
}

#[cfg(not(feature = "test-knobs"))]
pub(crate) fn fake_helper(_launch: crate::helper::Launch, log: &Log) -> Arc<Helper> {
    Helper::new(None, None, log.clone())
}

/// `--fake-helper`, or `--test-helper-start-delay-ms N`, which implies it (conformance 86 #13
/// gives only the delay): this binary again, as
/// `--as-fake-helper [--test-helper-start-delay-ms N]`.
#[cfg(feature = "test-knobs")]
fn fake_launch(knobs: &Knobs) -> Option<crate::helper::Launch> {
    if !knobs.fake_helper && knobs.helper_start_delay_ms.is_none() {
        return None;
    }
    let program = std::env::current_exe().ok()?;
    let mut args = vec![std::ffi::OsString::from("--as-fake-helper")];
    if let Some(ms) = knobs.helper_start_delay_ms {
        args.push("--test-helper-start-delay-ms".into());
        args.push(ms.to_string().into());
    }
    Some(crate::helper::Launch {
        program,
        args,
        envs: Vec::new(),
    })
}

/// `--test-sync-retry-ms` (test-knobs builds only).
#[cfg(feature = "test-knobs")]
pub(crate) fn apply_sync_retry(sync: &SyncNet, ms: Option<u64>) {
    if let Some(ms) = ms {
        sync.set_retry_ms(ms);
    }
}

#[cfg(not(feature = "test-knobs"))]
pub(crate) fn apply_sync_retry(_sync: &SyncNet, _ms: Option<u64>) {}

/// The front door's knobs: only under `--test` in a test-knobs build (`test.clock` included).
#[cfg(feature = "test-knobs")]
fn serve_knobs(k: &Knobs) -> crate::config::ServeKnobs {
    if !k.test {
        return crate::config::ServeKnobs::default();
    }
    crate::config::ServeKnobs {
        test: true,
        auth_timeout_ms: k.auth_timeout_ms,
        rate_limit: k.rate_limit,
        vsc_call_timeout_ms: k.vsc_call_timeout_ms,
        pair_approval_ms: k.pair_approval_ms,
        test_echo: k.test_echo,
    }
}

/// The running door. Clones share it; [`Door::stop`] (or dropping the last clone) stops it.
#[derive(Clone)]
pub struct Door {
    inner: Arc<DoorInner>,
}

struct DoorInner {
    rt: Mutex<Option<Runtime>>,
    /// The front door (M7).
    serve: Arc<Serve>,
    stopped: AtomicBool,
}

impl Drop for DoorInner {
    fn drop(&mut self) {
        stop_inner(self);
    }
}

/// Starts the door, the front door, on its own runtime. A failure has sent its `fatal` line.
/// Never blocks on the runtime.
pub fn start(cfg: DoorConfig) -> Result<Door, String> {
    #[cfg(feature = "test-knobs")]
    let knobs = cfg.knobs.clone();
    #[cfg(feature = "test-knobs")]
    let (extra_root, retry_ms, sync_retry_ms) = (
        knobs.extra_root.clone(),
        knobs.relay_retry_ms,
        knobs.sync_retry_ms,
    );
    #[cfg(not(feature = "test-knobs"))]
    let (extra_root, retry_ms, sync_retry_ms): (Option<PathBuf>, Option<u64>, Option<u64>) =
        (None, None, None);
    #[cfg(feature = "test-knobs")]
    let fake = fake_launch(&knobs);
    #[cfg(not(feature = "test-knobs"))]
    let fake = None;
    #[cfg(feature = "test-knobs")]
    let (front_knobs, test_web_root) = (
        serve_knobs(&knobs),
        knobs.web_root.clone().filter(|_| knobs.test),
    );
    #[cfg(not(feature = "test-knobs"))]
    let (front_knobs, test_web_root) = (crate::config::ServeKnobs::default(), None);
    let DoorConfig {
        config_dir,
        data_dir,
        version,
        services,
        web_root,
        helper_dir,
        demo_dir,
        on_line,
        log,
        host_pid,
        ..
    } = cfg;
    let log = Log::new(log);
    let tls_cfg = tls::client_config(extra_root.as_deref());
    if let Err(e) = &tls_cfg {
        log.scope("door").error(e);
    }
    let timings = match retry_ms {
        Some(ms) => Timings::default().with_retry_ms(ms),
        None => Timings::default(),
    };
    let built = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("tp-door")
        .enable_all()
        .build();
    let rt = match built {
        Ok(rt) => rt,
        Err(e) => {
            let message = format!("could not start the door runtime: {e}");
            on_line(&lines::fatal_line(&message).to_string());
            return Err(message);
        }
    };
    let setup = ServeSetup {
        config_dir,
        data_dir,
        version,
        services,
        web_root: test_web_root.or(web_root),
        helper_dir,
        demo_dir,
        on_line,
        log,
        host_pid,
        knobs: front_knobs,
        tls: tls_cfg,
        timings,
        sync_retry_ms,
        fake,
    };
    match managed::start(setup, &rt) {
        Ok(serve) => {
            let inner = DoorInner {
                rt: Mutex::new(Some(rt)),
                serve,
                stopped: AtomicBool::new(false),
            };
            Ok(Door {
                inner: Arc::new(inner),
            })
        }
        Err(e) => {
            rt.shutdown_background();
            Err(e)
        }
    }
}

fn stop_inner(inner: &DoorInner) {
    if inner.stopped.swap(true, Ordering::SeqCst) {
        return;
    }
    let rt = lock(&inner.rt).take();
    let Some(rt) = rt else {
        return;
    };
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let serve = Arc::clone(&inner.serve);
    rt.spawn(async move {
        serve.shutdown().await;
        let _ = tx.send(());
    });
    // Sockets 1001 + 500 ms first (§6.16), the relay client's stop and the helper part's
    // (releases 2 s, helper 2 s) are bounded: the whole sequence within 5 s.
    let _ = rx.recv_timeout(Duration::from_secs(5));
    rt.shutdown_background();
}

impl Door {
    /// A stdin control line: `pair.decide` (and `test.clock` under `--test`).
    pub fn control(&self, line: &str) {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            return;
        };
        self.inner.serve.control(&v);
    }

    /// The listener is bound (`ready` went out), or its failure (the `fatal` line went out).
    pub fn wait_ready(&self, timeout: Duration) -> Result<(), String> {
        if self.inner.stopped.load(Ordering::SeqCst) {
            return Err("the door is stopped".to_string());
        }
        self.inner.serve.wait_ready(timeout)
    }

    /// Stops the front door, the relay client and the sync transport; idempotent. Terminals
    /// never end (they live in termpocket-ptyd).
    pub fn stop(&self) {
        stop_inner(&self.inner);
    }

    /// `/status.relay`: the relay client's status, or null.
    pub fn relay_snapshot(&self) -> Value {
        self.inner.serve.relay_snapshot()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    #[test]
    fn unknown_methods() {
        let e = unknown("door.x");
        assert_eq!(e.message, "unknown method: door.x");
        assert_eq!((e.code, e.data), (None, None));
    }

    #[test]
    fn a_panicking_task_is_restarted() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let lines = Arc::new(Mutex::new(Vec::<String>::new()));
            let seen = Arc::clone(&lines);
            let sink = move |l: &str| seen.lock().unwrap().push(l.to_string());
            let log = Log::with_debug(Arc::new(sink), false);
            let runs = Arc::new(AtomicU64::new(0));
            let counter = Arc::clone(&runs);
            let factory = move || {
                let counter = Arc::clone(&counter);
                async move {
                    if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                        panic!("boom");
                    }
                }
            };
            let task = supervise("test task", &log, factory);
            let ended = tokio::time::timeout(Duration::from_secs(5), task).await;
            ended.unwrap().unwrap();
            assert_eq!(runs.load(Ordering::SeqCst), 2);
            let lines = lines.lock().unwrap().clone();
            let want = "ERROR [door] test task crashed: boom; restarting";
            assert!(lines.iter().any(|l| l.ends_with(want)));
        });
    }
}
