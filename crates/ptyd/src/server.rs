//! The ptyd process (§3.1-8): instance lock, pipe, info file, connections with the v1/v2
//! handshake, the outbound queues (§3.7), and the background ticks (checkpoint, scan, GC,
//! heartbeat, idle exit).
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::io::{AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tp_ipc::frame;
use tp_ipc::pipe::{Listener, Stream};
use tp_ipc::util::{lock, now_ms};
use tp_ipc::{auth, info, names, util};

use crate::log::Log;
use crate::opts;
use crate::registry::{Ctx, Hooks};

/// Pending outbound bytes per connection before it is closed (`client too slow`, D27).
const OUT_CAP: usize = 16 * 1024 * 1024;
/// Connections at once; more are refused at accept.
const MAX_CONNS: usize = 64;
const AUTH_DEADLINE: Duration = Duration::from_millis(5000);
const HEARTBEAT: Duration = Duration::from_secs(30);
const CHECKPOINT_EVERY: Duration = Duration::from_secs(30);
const GC_EVERY: Duration = Duration::from_secs(600);
const SCAN_FAST: Duration = Duration::from_secs(2);
const SCAN_SLOW: Duration = Duration::from_secs(30);
/// After a quit was requested, the process exits within this long even if a step hangs.
const EXIT_DEADLINE: Duration = Duration::from_secs(8);

// ------------------------------------------------------------------------------------------------
// Connections
// ------------------------------------------------------------------------------------------------

#[derive(Default)]
struct Out {
    buf: Vec<u8>,
    /// Lines queued while paused (they follow the reply that ends the pause).
    held: Vec<u8>,
    paused: bool,
    closed: bool,
    inflight: usize,
}

/// One authenticated connection: its outbound queue and its subscriptions.
pub(crate) struct Conn {
    pub id: u64,
    pub v2: bool,
    out: Mutex<Out>,
    wake: tokio::sync::Notify,
    subs: Mutex<HashSet<String>>,
    reader: Mutex<Option<tokio::task::AbortHandle>>,
    writer: Mutex<Option<tokio::task::AbortHandle>>,
    log: Log,
}

impl Conn {
    pub(crate) fn new(id: u64, v2: bool, log: Log) -> Arc<Conn> {
        Arc::new(Conn {
            id,
            v2,
            out: Mutex::new(Out::default()),
            wake: tokio::sync::Notify::new(),
            subs: Mutex::new(HashSet::new()),
            reader: Mutex::new(None),
            writer: Mutex::new(None),
            log,
        })
    }

    fn queue(&self, line: &str, now: bool) {
        let mut o = lock(&self.out);
        if o.closed {
            return;
        }
        let pending = o.buf.len() + o.held.len() + o.inflight + line.len() + 1;
        if pending > OUT_CAP {
            drop(o);
            self.log.warn(&format!(
                "connection {}: client too slow; closing it",
                self.id
            ));
            self.close_hard();
            return;
        }
        let target = if o.paused && !now {
            &mut o.held
        } else {
            &mut o.buf
        };
        target.extend_from_slice(line.as_bytes());
        target.push(b'\n');
        drop(o);
        self.wake.notify_one();
    }

    /// Queues one line (held while the connection is paused).
    pub(crate) fn send(&self, line: &str) {
        self.queue(line, false);
    }

    /// Queues one line ahead of what a pause holds (the reply that ends the pause).
    pub(crate) fn send_now(&self, line: &str) {
        self.queue(line, true);
    }

    /// Holds events (I1/I3/I6): spawn and restore pause the requesting connection, so the reply
    /// is queued before any event of the new process.
    pub(crate) fn pause(&self) {
        lock(&self.out).paused = true;
    }

    pub(crate) fn resume(&self) {
        let mut o = lock(&self.out);
        o.paused = false;
        let held = std::mem::take(&mut o.held);
        o.buf.extend_from_slice(&held);
        drop(o);
        self.wake.notify_one();
    }

    /// Ends the connection; what is queued is still written (a `shutdown` reply).
    pub(crate) fn close(&self) {
        {
            let mut o = lock(&self.out);
            o.closed = true;
            let held = std::mem::take(&mut o.held);
            o.buf.extend_from_slice(&held);
        }
        self.wake.notify_one();
        if let Some(h) = lock(&self.reader).take() {
            h.abort();
        }
    }

    /// Ends the connection at once, dropping what is queued (a client too slow to read).
    fn close_hard(&self) {
        {
            let mut o = lock(&self.out);
            o.closed = true;
            o.buf.clear();
            o.held.clear();
        }
        self.close();
        if let Some(h) = lock(&self.writer).take() {
            h.abort();
        }
    }

    pub(crate) fn subscribe(&self, sid: &str) {
        lock(&self.subs).insert(sid.to_string());
    }

    pub(crate) fn unsubscribe(&self, sid: &str) {
        lock(&self.subs).remove(sid);
    }

    fn subscribed(&self, sid: &str) -> bool {
        lock(&self.subs).contains(sid)
    }

    /// The next bytes to write, or None once closed.
    async fn next_chunk(&self) -> Option<Vec<u8>> {
        loop {
            {
                let mut o = lock(&self.out);
                o.inflight = 0;
                if !o.buf.is_empty() {
                    let chunk = std::mem::take(&mut o.buf);
                    o.inflight = chunk.len();
                    return Some(chunk);
                }
                if o.closed {
                    return None;
                }
            }
            self.wake.notified().await;
        }
    }

    #[cfg(test)]
    pub(crate) fn take_output(&self) -> String {
        let mut o = lock(&self.out);
        String::from_utf8_lossy(&std::mem::take(&mut o.buf)).into_owned()
    }
}

/// Every authenticated connection, for events.
pub(crate) struct Hub {
    conns: Mutex<Vec<Arc<Conn>>>,
    next: AtomicU64,
    log: Log,
}

impl Hub {
    pub(crate) fn new(log: Log) -> Hub {
        Hub {
            conns: Mutex::new(Vec::new()),
            next: AtomicU64::new(1),
            log,
        }
    }

    pub(crate) fn add(&self, c: Arc<Conn>) {
        lock(&self.conns).push(c);
    }

    fn remove(&self, id: u64) {
        lock(&self.conns).retain(|c| c.id != id);
    }

    pub(crate) fn count(&self) -> usize {
        lock(&self.conns).len()
    }

    /// An event: `v1` to every v1 connection, `v2` to every v2 connection — for `data`
    /// (`data_of`) only to the ones subscribed to that sid.
    pub(crate) fn emit<A: AsRef<str>, B: AsRef<str>>(
        &self,
        v1: Option<A>,
        v2: Option<B>,
        data_of: Option<&str>,
    ) {
        for c in lock(&self.conns).iter() {
            if c.v2 {
                if let Some(line) = &v2 {
                    if data_of.is_none_or(|sid| c.subscribed(sid)) {
                        c.send(line.as_ref());
                    }
                }
            } else if let Some(line) = &v1 {
                c.send(line.as_ref());
            }
        }
    }

    /// Can a client answer terminal queries for this session (any v1 connection, or a v2
    /// connection subscribed to it)?
    pub(crate) fn viewer(&self, sid: &str) -> bool {
        lock(&self.conns).iter().any(|c| !c.v2 || c.subscribed(sid))
    }

    /// Is any v2 connection subscribed to this session?
    pub(crate) fn subscribed(&self, sid: &str) -> bool {
        lock(&self.conns).iter().any(|c| c.v2 && c.subscribed(sid))
    }

    fn close_all(&self) {
        let all: Vec<Arc<Conn>> = lock(&self.conns).drain(..).collect();
        for c in all {
            c.close();
        }
        self.log.debug("all connections closed");
    }
}

// ------------------------------------------------------------------------------------------------
// Serving a listener (the main pipe, and the legacy face of legacy.rs)
// ------------------------------------------------------------------------------------------------

/// Connections open on every face (main pipe and legacy face), capped at `MAX_CONNS`.
static OPEN: AtomicUsize = AtomicUsize::new(0);

/// Accepts connections on `listener` with `secret` until the task is aborted (the main pipe,
/// and the legacy face of legacy.rs).
pub(crate) async fn accept_loop(ctx: Arc<Ctx>, mut listener: Listener, secret: String) {
    let secret: Arc<str> = Arc::from(secret);
    loop {
        match listener.accept().await {
            Ok(stream) => {
                if OPEN.load(Ordering::SeqCst) >= MAX_CONNS {
                    ctx.log.warn("connection refused: too many connections");
                    drop(stream);
                    continue;
                }
                OPEN.fetch_add(1, Ordering::SeqCst);
                let (ctx2, secret2) = (Arc::clone(&ctx), Arc::clone(&secret));
                tokio::spawn(async move {
                    connection(ctx2, stream, secret2).await;
                    OPEN.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Err(e) => {
                ctx.log.warn(&format!("accept: {e}"));
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// Reads one JSON message line; None ends the connection (EOF, too long, not JSON, a scalar).
async fn read_msg(rd: &mut BufReader<ReadHalf<Stream>>, cap: usize) -> Option<Value> {
    loop {
        let line = match frame::read_line(rd, cap).await {
            Ok(Some(l)) => l,
            Ok(None) | Err(_) => return None,
        };
        if line.trim().is_empty() {
            continue;
        }
        let clean = frame::scrub_lone_surrogates(&line);
        let v: Value = serde_json::from_str(&clean).ok()?;
        // As `typeof msg === 'object'`: arrays pass (and carry no op).
        return (v.is_object() || v.is_array()).then_some(v);
    }
}

async fn write_line(wr: &mut WriteHalf<Stream>, line: &str) -> bool {
    let mut bytes = Vec::with_capacity(line.len() + 1);
    bytes.extend_from_slice(line.as_bytes());
    bytes.push(b'\n');
    wr.write_all(&bytes).await.is_ok()
}

/// One connection: handshake (5 s, 4096-byte lines), then requests (8 MiB lines).
async fn connection(ctx: Arc<Ctx>, stream: Stream, secret: Arc<str>) {
    let (rd, mut wr) = tokio::io::split(stream);
    let mut rd = BufReader::new(rd);
    let handshake = tokio::time::timeout(AUTH_DEADLINE, async {
        let hello = read_msg(&mut rd, frame::PREAUTH_CAP).await?;
        let cn = hello.get("nonce").and_then(Value::as_str)?.to_string();
        if hello.get("op").and_then(Value::as_str) != Some("hello") || !auth::valid_nonce(&cn) {
            return None;
        }
        let v2 = hello
            .get("want")
            .and_then(Value::as_f64)
            .is_some_and(|w| w >= 2.0);
        let sn = util::b64url(&util::random_bytes(32).ok()?);
        let proof = auth::proof(&secret, auth::HOST_LABEL, &cn, &sn);
        let line = format!(
            "{{\"t\":\"hello\",\"nonce\":{},\"proof\":{},\"pid\":{},\"protocol\":{}}}",
            crate::session::js(&sn),
            crate::session::js(&proof),
            std::process::id(),
            if v2 { 2 } else { 1 }
        );
        if !write_line(&mut wr, &line).await {
            return None;
        }
        let authm = read_msg(&mut rd, frame::PREAUTH_CAP).await?;
        let expected = auth::proof(&secret, auth::CLIENT_LABEL, &sn, &cn);
        let given = authm.get("proof").and_then(Value::as_str).unwrap_or("");
        if authm.get("op").and_then(Value::as_str) != Some("auth") || !auth::ct_eq(&expected, given)
        {
            ctx.log.warn("pty host: client failed to authenticate");
            return None;
        }
        Some(v2)
    })
    .await;
    let Ok(Some(v2)) = handshake else {
        return;
    };
    let id = ctx.hub.next.fetch_add(1, Ordering::SeqCst);
    let conn = Conn::new(id, v2, ctx.log.clone());
    // I3: subscribed to events before the ready list is taken.
    conn.pause();
    ctx.hub.add(Arc::clone(&conn));
    conn.send_now(&crate::ops::ready_line(&ctx, v2));
    conn.resume();
    ctx.log.info(&format!(
        "agent connected ({} client(s), {} session(s))",
        ctx.hub.count(),
        ctx.reg.all().len()
    ));
    let writer = {
        let conn = Arc::clone(&conn);
        tokio::spawn(async move {
            while let Some(chunk) = conn.next_chunk().await {
                if wr.write_all(&chunk).await.is_err() {
                    conn.close_hard();
                    break;
                }
            }
            let _ = wr.shutdown().await;
        })
    };
    *lock(&conn.writer) = Some(writer.abort_handle());
    let reader = {
        let (ctx, conn) = (Arc::clone(&ctx), Arc::clone(&conn));
        tokio::spawn(async move {
            while let Some(msg) = read_msg(&mut rd, frame::LINE_CAP).await {
                crate::ops::dispatch(&ctx, &conn, msg).await;
            }
        })
    };
    *lock(&conn.reader) = Some(reader.abort_handle());
    let _ = reader.await;
    conn.close();
    ctx.hub.remove(conn.id);
    let _ = writer.await;
    ctx.log
        .info(&format!("agent disconnected ({} left)", ctx.hub.count()));
}

// ------------------------------------------------------------------------------------------------
// Process
// ------------------------------------------------------------------------------------------------

#[cfg(windows)]
fn platform_init() {
    use windows::Win32::System::Console::SetConsoleCtrlHandler;
    // Clear an inherited "ignore Ctrl+C" flag, which every shell would inherit (§4.4, D5).
    // SAFETY: a plain Win32 call with no handler.
    unsafe {
        let _ = SetConsoleCtrlHandler(None, false);
    }
}

#[cfg(unix)]
fn platform_init() {
    // SIGINT and SIGHUP are ignored (§3.1-8); children get every signal back in pre_exec.
    // SAFETY: setting dispositions to SIG_IGN is async-signal-safe and has no handler.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
}

/// `<data>/sessions`: created once with the protected, inheritable DACL (Windows) or 0700 and
/// the Time Machine exclusion (macOS), §2.2.
fn prepare_sessions_dir(ctx: &Ctx) {
    let dir = ctx.sessions_dir();
    let fresh = !dir.exists();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        ctx.log
            .error(&format!("cannot create the sessions folder: {e}"));
        return;
    }
    if fresh {
        if let Err(e) = util::protect_dir(&dir) {
            ctx.log
                .warn(&format!("cannot protect the sessions folder: {e}"));
        }
        exclude_from_backup(&dir);
    }
}

#[cfg(target_os = "macos")]
fn exclude_from_backup(dir: &std::path::Path) {
    use std::os::unix::ffi::OsStrExt;
    // The sticky exclusion `tmutil addexclusion` sets: a binary plist of "com.apple.backupd".
    const NAME: &[u8] = b"com.apple.metadata:com_apple_backup_excludeItem\0";
    const VALUE: [u8; 61] = [
        0x62, 0x70, 0x6c, 0x69, 0x73, 0x74, 0x30, 0x30, 0x5f, 0x10, 0x11, 0x63, 0x6f, 0x6d, 0x2e,
        0x61, 0x70, 0x70, 0x6c, 0x65, 0x2e, 0x62, 0x61, 0x63, 0x6b, 0x75, 0x70, 0x64, 0x08, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x1c,
    ];
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return;
    };
    // SAFETY: NUL-terminated name and path; the value buffer outlives the call.
    unsafe {
        libc::setxattr(
            path.as_ptr(),
            NAME.as_ptr().cast(),
            VALUE.as_ptr().cast(),
            VALUE.len(),
            0,
            0,
        );
    }
}

#[cfg(not(target_os = "macos"))]
fn exclude_from_backup(_dir: &std::path::Path) {}

fn spawner() -> crate::session::SpawnFn {
    #[cfg(windows)]
    {
        crate::pty_win::spawn
    }
    #[cfg(unix)]
    {
        crate::pty_unix::spawn
    }
}

/// Starts a named background thread; a failure is logged (the feature is then off).
fn thread(ctx: &Arc<Ctx>, name: &str, body: impl FnOnce(Arc<Ctx>) + Send + 'static) {
    let ctx2 = Arc::clone(ctx);
    if let Err(e) = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || body(ctx2))
    {
        ctx.log.error(&format!("cannot start {name}: {e}"));
    }
}

fn start_ticks(ctx: &Arc<Ctx>) {
    // Segments, VT unload (1 s) and checkpoints (30 s).
    thread(ctx, "tp-ptyd-tick", |ctx| {
        let mut last_checkpoint = Instant::now();
        loop {
            std::thread::sleep(Duration::from_secs(1));
            ctx.reg.maintain(&ctx);
            if last_checkpoint.elapsed() >= CHECKPOINT_EVERY {
                last_checkpoint = Instant::now();
                ctx.reg.checkpoint_some(&ctx);
            }
        }
    });
    // Busy, Claude and cwd scans: every 2 s while active, else every 30 s (§4.8).
    thread(ctx, "tp-ptyd-scan", |ctx| {
        let mut last = Instant::now();
        let mut checked: Option<Instant> = None;
        loop {
            std::thread::sleep(SCAN_FAST);
            // Activity at or after the previous check, not only in the last 2 s: the scan itself
            // and a late wake-up make the gap longer than 2 s, so output that came in between (the
            // prompt after a `cd`, Claude's first screen) would otherwise wait for the 30 s tick.
            // Instants, not durations, so nothing falls between two checks. The first check always
            // scans: a session may have started, and its shell printed all it prints, before this
            // thread did.
            let now = Instant::now();
            let active = checked.is_none_or(|at| ctx.reg.active_since(at));
            checked = Some(now);
            if active || last.elapsed() >= SCAN_SLOW {
                last = Instant::now();
                ctx.reg.scan(&ctx);
            }
        }
    });
    // GC: every 10 minutes and after each rotation.
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    ctx.reg.set_gc_kick(tx);
    thread(ctx, "tp-ptyd-gc", move |ctx| loop {
        let _ = rx.recv_timeout(GC_EVERY);
        while rx.try_recv().is_ok() {}
        if !crate::adopt::draining() {
            ctx.reg.gc(&ctx);
        }
    });
    // Heartbeat `alive.json` (primary only).
    thread(ctx, "tp-ptyd-alive", |ctx| {
        let file = ctx.opts.data.join("ptyd").join("alive.json");
        loop {
            if !crate::adopt::draining() {
                let text = format!(
                    "{{\"pid\":{},\"version\":{},\"bootId\":{},\"at\":{}}}",
                    std::process::id(),
                    crate::session::js(&ctx.opts.version),
                    crate::session::js(&ctx.boot_id),
                    now_ms()
                );
                if let Err(e) = util::atomic_write(&file, text.as_bytes()) {
                    ctx.log.debug(&format!("alive.json: {e}"));
                }
            }
            std::thread::sleep(HEARTBEAT);
        }
    });
    // Idle exit: no live session and no client for --idle-ms.
    thread(ctx, "tp-ptyd-idle", |ctx| {
        let period = Duration::from_millis((ctx.opts.idle_ms / 4).clamp(50, 30_000));
        let mut idle_since: Option<Instant> = None;
        loop {
            std::thread::sleep(period);
            let (_, live, _, _) = ctx.reg.counts();
            if live == 0 && ctx.hub.count() == 0 {
                let since = *idle_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= Duration::from_millis(ctx.opts.idle_ms) {
                    ctx.log.info(&format!(
                        "no sessions and no agent for {} s; exiting",
                        ctx.opts.idle_ms / 1000
                    ));
                    ctx.request_quit("idle");
                    return;
                }
            } else {
                idle_since = None;
            }
        }
    });
}

/// `termpocket-ptyd [serve] …`. Exit codes: 0, 1 (bad arguments, failure), 3 (pipe or lock in
/// use), 4 (EOWNED: the `--v1-info` file belongs to another live host).
pub(crate) fn run(args: &[String]) -> i32 {
    let opts = match opts::parse(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("termpocket-ptyd: {e}");
            return 1;
        }
    };
    if let Err(e) = std::fs::create_dir_all(opts.data.join("ptyd")) {
        eprintln!(
            "termpocket-ptyd: cannot create {}: {e}",
            opts.data.display()
        );
        return 1;
    }
    // The lock comes first: a second instance exits before it touches any session or upstream.
    let _lock = match util::instance_lock(&names::ptyd_lock(&opts.data, &opts.version)) {
        Ok(Some(l)) => l,
        Ok(None) => return 3,
        Err(e) => {
            eprintln!("termpocket-ptyd: {e}");
            return 1;
        }
    };
    let log = Log::open(&opts.log_dir, &opts.version, opts.debug);
    if let Some(v1) = &opts.v1_info {
        if let Some(i) = info::read_legacy(v1) {
            if i.pid != std::process::id() && util::pid_alive(i.pid) {
                log.error(&format!(
                    "{} belongs to the live host {}",
                    v1.display(),
                    i.pid
                ));
                return 4;
            }
        }
    }
    platform_init();
    let _ = std::env::set_current_dir(crate::cwd::home_dir());
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("tp-ptyd-rt")
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            log.error(&format!("cannot start the runtime: {e}"));
            return 1;
        }
    };
    let boot_id = opts
        .test_boot_id
        .clone()
        .unwrap_or_else(crate::boot::boot_id);
    let exe = std::env::current_exe().unwrap_or_default();
    let pipe_name = match &opts.pipe {
        Some(p) => p.clone(),
        None => match names::ptyd_pipe(&opts.version, &opts.data_arg) {
            Ok(p) => p,
            Err(e) => {
                log.error(&format!("cannot name the pipe: {e}"));
                return 1;
            }
        },
    };
    let ctx = Ctx::new(opts, log, boot_id, exe, rt.handle().clone(), spawner());
    crate::cwd::set_probe_enabled(!ctx.opts.no_cwd_probe);
    prepare_sessions_dir(&ctx);
    let listener = {
        let _guard = rt.enter();
        tp_ipc::pipe::bind(&pipe_name)
    };
    let listener = match listener {
        Ok(l) => l,
        Err(e) => {
            ctx.log.error(&e);
            return if e.contains("in use") { 3 } else { 1 };
        }
    };
    let secret = match auth::new_secret() {
        Ok(s) => s,
        Err(e) => {
            ctx.log.error(&format!("cannot make a secret: {e}"));
            return 1;
        }
    };
    if let Err(e) = ctx.store.start(Arc::new(Hooks(Arc::downgrade(&ctx)))) {
        ctx.log.error(&e);
        return 1;
    }
    ctx.reg.load_state();
    let newly = crate::dormant::scan_on_start(&ctx);
    let main = rt.spawn(accept_loop(Arc::clone(&ctx), listener, secret.clone()));
    crate::adopt::start(&ctx);
    ctx.reg.gc(&ctx);
    let info_file = ctx
        .opts
        .info
        .clone()
        .unwrap_or_else(|| names::ptyd_info(&ctx.opts.data, &ctx.opts.version));
    let info = info::PtydInfo {
        pid: std::process::id(),
        pipe: pipe_name.clone(),
        secret: secret.clone(),
        started_at: ctx.started_at,
        version: ctx.opts.version.clone(),
        protocol: 2,
        exe: ctx.exe.to_string_lossy().into_owned(),
        data_dir: ctx.opts.data_arg.clone(),
        boot_id: ctx.boot_id.clone(),
    };
    if let Err(e) = info::write_ptyd(&info_file, &info) {
        ctx.log.error(&format!("cannot write the info file: {e}"));
        return 1;
    }
    if let Some(v1) = &ctx.opts.v1_info {
        let legacy = info::LegacyInfo {
            pid: std::process::id(),
            pipe: pipe_name.clone(),
            secret: secret.clone(),
            started_at: ctx.started_at,
            version: ctx.opts.version.clone(),
            protocol: 1,
        };
        if let Err(e) = info::write_legacy(v1, &legacy) {
            ctx.log.warn(&format!("cannot write {}: {e}", v1.display()));
        }
    }
    if !ctx.opts.no_legacy {
        crate::legacy::start(&ctx);
    }
    crate::dormant::schedule_auto_restore(&ctx, newly);
    start_ticks(&ctx);
    ctx.log.info(&format!(
        "ptyd {} started (pid {}) on {pipe_name}",
        ctx.opts.version,
        std::process::id()
    ));
    rt.block_on(ctx.quit.notified());
    // Whatever a step below waits on (a pipe instance, a console closing), the process ends:
    // the orderly part has this long, then the exit is forced.
    let forced = std::thread::Builder::new()
        .name("tp-ptyd-exit".into())
        .spawn(|| {
            std::thread::sleep(EXIT_DEADLINE);
            std::process::exit(0);
        });
    if forced.is_err() {
        ctx.log.warn("cannot start the exit watchdog");
    }
    let reason = lock(&ctx.quit_reason).clone().unwrap_or_default();
    ctx.log.info(&format!("pty host shutting down ({reason})"));
    main.abort();
    ctx.hub.close_all();
    crate::legacy::release(&ctx);
    info::remove_if_secret(&info_file, &secret);
    if let Some(v1) = &ctx.opts.v1_info {
        info::remove_if_secret(v1, &secret);
    }
    if !ctx.store.flush(false, Duration::from_secs(2)) {
        ctx.log.warn("the store did not finish before exit");
    }
    rt.shutdown_timeout(Duration::from_millis(500));
    0
}
