//! The shared context of a ptyd process and the registry of its sessions (§2.4, §4.3–§4.5).
//!
//! Lock order: registry → (released) → session → hub → connection. The registry lock is only
//! held to find, insert or remove sessions, never while a session lock is taken.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tp_ipc::proto;
use tp_ipc::util::{atomic_write, lock, now_ms};

use crate::adopt::Upstream;
use crate::log::Log;
use crate::opts::Opts;
use crate::server::Hub;
use crate::session::{self, Backend, PtyReq, Session, SpawnFn, State};
use crate::shell::{self, ArgsSpec, Argv, EnvSpec, Profile};
use crate::store::{Job, LogRef, Store, StoreHooks, META_FILE};
use crate::vt::{Vt, HISTORY_LINES};

/// Exited sessions kept before the oldest are pruned (real exits only, §3.1-7).
pub(crate) const MAX_EXITED: usize = 32;
const DORMANT_CAP: usize = 64;
const DORMANT_MAX_AGE_MS: u64 = 30 * 24 * 3600 * 1000;
/// A folder without a readable meta.json older than this is a crash during creation.
const ORPHAN_AGE: Duration = Duration::from_secs(24 * 3600);
/// A real exit is committed (meta, snapshot, prune) this long after it (§4.5).
const COMMIT_DELAY: Duration = Duration::from_secs(3);
/// A Claude profile spawn counts as running this long before a scan may say otherwise.
const PROFILE_GRACE_MS: u64 = 30_000;

// ------------------------------------------------------------------------------------------------
// Context
// ------------------------------------------------------------------------------------------------

/// `meta.holder`: the process that writes a session folder.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Holder {
    pub kind: String,
    pub pid: u32,
    pub pid_start: Option<String>,
    pub version: String,
    pub boot_id: String,
}

pub(crate) struct Ctx {
    pub opts: Opts,
    pub reg: Registry,
    pub store: Store,
    pub log: Log,
    pub boot_id: String,
    pub exe: PathBuf,
    pub rt: tokio::runtime::Handle,
    /// 0, or `endingAt` ms (§5.1).
    pub ending: AtomicU64,
    pub hub: Hub,
    pub started_at: u64,
    pub spawner: SpawnFn,
    pub holder: Holder,
    /// Set once when the process is shutting down (with the reason).
    pub quit_reason: Mutex<Option<String>>,
    pub quit: tokio::sync::Notify,
}

impl Ctx {
    pub(crate) fn new(
        opts: Opts,
        log: Log,
        boot_id: String,
        exe: PathBuf,
        rt: tokio::runtime::Handle,
        spawner: SpawnFn,
    ) -> Arc<Ctx> {
        let history = !opts.no_history && crate::dormant::read_policy(&opts.data).history_on_disk;
        let pid = std::process::id();
        let holder = Holder {
            kind: "ptyd".to_string(),
            pid,
            pid_start: tp_ipc::util::process_start(pid),
            version: opts.version.clone(),
            boot_id: boot_id.clone(),
        };
        let ctx = Arc::new(Ctx {
            reg: Registry::new(opts.first_id, opts.data.clone()),
            store: Store::new(log.clone(), opts.log_cap, history),
            hub: Hub::new(log.clone()),
            opts,
            log,
            boot_id,
            exe,
            rt,
            ending: AtomicU64::new(0),
            started_at: now_ms(),
            spawner,
            holder,
            quit_reason: Mutex::new(None),
            quit: tokio::sync::Notify::new(),
        });
        let _ = ctx.reg.ctx.set(Arc::downgrade(&ctx));
        ctx
    }

    pub(crate) fn sessions_dir(&self) -> PathBuf {
        self.opts.data.join("sessions")
    }

    /// Asks the main thread to shut down (first reason wins).
    pub(crate) fn request_quit(&self, reason: &str) {
        let mut q = lock(&self.quit_reason);
        if q.is_none() {
            *q = Some(reason.to_string());
            self.quit.notify_one();
        }
    }

    pub(crate) fn quitting(&self) -> bool {
        lock(&self.quit_reason).is_some()
    }
}

// ------------------------------------------------------------------------------------------------
// meta.json
// ------------------------------------------------------------------------------------------------

/// `meta.proxyOf`: the upstream of a proxied session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct ProxyOf {
    pub kind: String,
    pub sid: String,
}

/// `meta.json` of §4.3, in file order. `cleanEnd` (last) records that everything up to `seq`
/// reached the disk (the exit commit, a checkpoint during end-session): a load without it adds
/// the D7 jump.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct SessionMeta {
    pub v: u32,
    pub uid: String,
    pub id: String,
    pub created_at: u64,
    pub started_at: u64,
    pub title: String,
    pub title_set: bool,
    pub shell: String,
    pub args: Value,
    pub cwd: String,
    pub cwd_now: Option<String>,
    pub cols: u16,
    pub rows: u16,
    pub profile: String,
    pub mirror_window_id: Option<String>,
    pub exited: bool,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub ended_at: Option<u64>,
    pub end_reason: Option<String>,
    pub seq: u64,
    pub last_output_at: u64,
    pub checkpoint_at: u64,
    pub holder: Option<Holder>,
    pub proxy_of: Option<ProxyOf>,
    pub claude: Option<Value>,
    pub restore_count: u64,
    pub logs: Vec<LogRef>,
    pub clean_end: bool,
    /// The process id (not stored: after a reload it is unknown).
    #[serde(skip)]
    pub pid: Option<u32>,
}

/// A partial meta change (`None` = unchanged; `Some(None)` clears a nullable key).
#[derive(Clone, Debug, Default)]
pub(crate) struct MetaUpdate {
    pub title: Option<String>,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    pub pid: Option<u32>,
    pub mirror_window_id: Option<Option<String>>,
    pub end_reason: Option<Option<String>>,
    pub ended_at: Option<Option<u64>>,
    pub claude: Option<Option<Value>>,
    pub cwd_now: Option<String>,
}

/// A live session as the scans see it.
#[derive(Clone, Debug)]
pub(crate) struct LiveRef {
    pub sid: String,
    pub pid: Option<u32>,
    pub session_dir: PathBuf,
    pub shell: String,
}

/// What `spawn` starts (v1 and v2 arguments, already coerced).
#[derive(Clone, Debug)]
pub(crate) struct SpawnReq {
    pub shell: Option<String>,
    pub args: ArgsSpec,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    pub title: Option<String>,
    /// v2 `userTitle`: the create title is a name the user typed (`titleSet`), not a default.
    pub user_title: bool,
    pub env: EnvSpec,
    pub profile: Profile,
    pub integration: bool,
    pub mirror_window_id: Option<String>,
    /// v2 `seed` (C8.6): output shown before the shell's own, sanitized (seed.rs).
    pub seed: Option<String>,
    /// v2 `seedMarker`: a dim line after the seed, control characters removed.
    pub seed_marker: Option<String>,
    /// v2 `claudeResume`: a Claude conversation resumed once the prompt is ready.
    pub claude_resume: Option<ClaudeResume>,
}

/// v2 `spawn {claudeResume}` (C8.6), checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeResume {
    /// A UUID, lowercase.
    pub session_id: String,
    /// Carried flags, as tokens (claude::carried_flags).
    pub args: Vec<String>,
    /// `--fork-session`.
    pub fork: bool,
    /// `claude`, or a launcher (`^[A-Za-z0-9._-]{1,64}$`).
    pub cmd: String,
    /// A transcript file typed in place of the id.
    pub from_path: Option<PathBuf>,
}

/// The config folder of a `claudeResume` (C8.6): `envAdd.CLAUDE_CONFIG_DIR`, else the folder
/// whose launcher (`claudeLaunch`) is its command.
fn resume_config_dir(req: &SpawnReq, launch: &BTreeMap<String, String>) -> Option<PathBuf> {
    let cr = req.claude_resume.as_ref()?;
    if let EnvSpec::Fresh(pairs) = &req.env {
        let given = pairs
            .iter()
            .find(|(k, v)| k == "CLAUDE_CONFIG_DIR" && !v.is_empty());
        if let Some((_, dir)) = given {
            return Some(PathBuf::from(dir));
        }
    }
    let (name, _) = launch.iter().find(|(_, cmd)| **cmd == cr.cmd)?;
    Some(crate::cwd::home_dir().join(name))
}

fn new_uid() -> Result<String, String> {
    Ok(tp_ipc::util::hex(&tp_ipc::util::random_bytes(16)?))
}

/// The number of a `p<N>` id.
fn id_number(id: &str) -> Option<u64> {
    let digits = id.strip_prefix('p')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

// ------------------------------------------------------------------------------------------------
// Registry
// ------------------------------------------------------------------------------------------------

struct Inner {
    sessions: Vec<Arc<Session>>,
    /// Killed sessions whose process has not exited yet (their `exit` is still due).
    dying: Vec<Arc<Session>>,
    next: u64,
}

impl Inner {
    /// The local id for a session that wants `wanted`: kept when free; a different session
    /// holding it (§2.4 collision) gives a fresh `p<N>`.
    fn claim_id(&mut self, wanted: &str, created_at: u64) -> String {
        let taken = self.sessions.iter().position(|s| s.sid == wanted);
        match taken {
            None if id_number(wanted).is_some() => {
                self.bump(wanted);
                wanted.to_string()
            }
            Some(i)
                if self
                    .sessions
                    .get(i)
                    .is_some_and(|s| replaceable(s, created_at)) =>
            {
                self.sessions.remove(i);
                self.bump(wanted);
                wanted.to_string()
            }
            _ => self.alloc(),
        }
    }

    fn alloc(&mut self) -> String {
        let id = format!("p{}", self.next);
        self.next += 1;
        id
    }

    fn bump(&mut self, id: &str) {
        if let Some(n) = id_number(id) {
            self.next = self.next.max(n.saturating_add(1));
        }
    }
}

/// The seed of a session adopted from an older Node host is only its ring (the last 256 KiB):
/// the cursor-hide a program sent once (Claude Code's pickers) may have left it, and the model
/// would then show a cursor the program hid, in every snapshot, until the program toggles it again.
/// ConPTY ends every frame it paints with a visible cursor with `CSI ? 25 h`, so on Windows a
/// non-empty ring with no DECTCEM at all was painted with the cursor hidden. (A newer Node host
/// starts its ring with the modes of the output it dropped, so its seed has a DECTCEM whenever the
/// program set one.)
fn node_seed_hides_cursor(node: bool, seed: &str) -> bool {
    cfg!(windows) && node && !seed.is_empty() && !crate::vt::has_dectcem(seed.as_bytes())
}

/// A Node host's ring this long wrapped: it trims to exactly its 256 KiB (less a partial UTF-8
/// character), so its head was cut at an arbitrary byte.
const NODE_RING_WRAPPED: usize = 256 * 1024 - 4;

/// Where the model's feed of a Node seed starts: an older host's wrapped ring may begin inside an
/// escape sequence, whose parameters the model would print as text (`135;255;0m` on the top row).
/// Up to the first ESC, or past the first line feed, within 4 KiB; 0 when the ring did not wrap,
/// starts with ESC, or has neither near its head. Always an ASCII byte: the rest stays UTF-8.
fn node_seed_head(seed: &[u8]) -> usize {
    if seed.len() < NODE_RING_WRAPPED || seed.first() == Some(&0x1b) {
        return 0;
    }
    match seed
        .iter()
        .take(4096)
        .position(|&c| c == 0x1b || c == b'\n')
    {
        Some(i) if seed.get(i) == Some(&b'\n') => i + 1,
        Some(i) => i,
        None => 0,
    }
}

/// A loaded (not running) copy of the same session (same `createdAt`) may be replaced.
fn replaceable(s: &Session, created_at: u64) -> bool {
    let st = s.lock();
    st.meta.created_at == created_at && !st.live()
}

pub(crate) struct Registry {
    inner: Mutex<Inner>,
    data: PathBuf,
    ctx: OnceLock<Weak<Ctx>>,
    gc_kick: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

impl Registry {
    fn new(first_id: u64, data: PathBuf) -> Registry {
        Registry {
            inner: Mutex::new(Inner {
                sessions: Vec::new(),
                dying: Vec::new(),
                next: first_id.max(1),
            }),
            data,
            ctx: OnceLock::new(),
            gc_kick: Mutex::new(None),
        }
    }

    fn ctx(&self) -> Option<Arc<Ctx>> {
        self.ctx.get().and_then(Weak::upgrade)
    }

    fn state_file(&self) -> PathBuf {
        self.data.join("ptyd").join("state.json")
    }

    pub(crate) fn find(&self, sid: &str) -> Option<Arc<Session>> {
        lock(&self.inner)
            .sessions
            .iter()
            .find(|s| s.sid == sid)
            .cloned()
    }

    fn find_any(&self, sid: &str) -> Option<Arc<Session>> {
        let g = lock(&self.inner);
        g.sessions
            .iter()
            .chain(g.dying.iter())
            .find(|s| s.sid == sid)
            .cloned()
    }

    fn find_uid(&self, uid: &str) -> Option<Arc<Session>> {
        let g = lock(&self.inner);
        g.sessions
            .iter()
            .chain(g.dying.iter())
            .find(|s| s.uid == uid)
            .cloned()
    }

    pub(crate) fn all(&self) -> Vec<Arc<Session>> {
        lock(&self.inner).sessions.clone()
    }

    /// The `nextId` of `ready` and `list`.
    pub(crate) fn next_value(&self) -> u64 {
        lock(&self.inner).next
    }

    /// Raises `nextId` to at least `at_least` (adopted hosts' `nextId`, §2.4); returns it.
    pub(crate) fn next_id(&self, at_least: u64) -> u64 {
        let n = {
            let mut g = lock(&self.inner);
            g.next = g.next.max(at_least);
            g.next
        };
        self.save_state(n);
        n
    }

    /// `state.json` → `nextId` (start, §2.4).
    pub(crate) fn load_state(&self) {
        let file = self.state_file();
        let n = std::fs::read_to_string(&file)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.get("nextId").and_then(Value::as_u64));
        if let Some(n) = n {
            let mut g = lock(&self.inner);
            g.next = g.next.max(n);
        }
    }

    fn save_state(&self, n: u64) {
        let text = format!("{{\"v\":1,\"nextId\":{n}}}");
        if let Err(e) = atomic_write(&self.state_file(), text.as_bytes()) {
            if let Some(ctx) = self.ctx() {
                ctx.log.warn(&format!("cannot write state.json: {e}"));
            }
        }
    }

    pub(crate) fn live(&self) -> Vec<LiveRef> {
        self.all()
            .iter()
            .filter_map(|s| {
                let st = s.lock();
                st.live().then(|| LiveRef {
                    sid: s.sid.clone(),
                    pid: st.meta.pid,
                    session_dir: s.dir.clone(),
                    shell: st.meta.shell.clone(),
                })
            })
            .collect()
    }

    pub(crate) fn meta(&self, sid: &str) -> Option<SessionMeta> {
        let s = self.find(sid)?;
        let st = s.lock();
        let mut m = st.meta.clone();
        m.seq = st.ring.end();
        Some(m)
    }

    // --------------------------------------------------------------------------------------------
    // Spawn and restore
    // --------------------------------------------------------------------------------------------

    pub(crate) fn spawn(&self, ctx: &Arc<Ctx>, req: SpawnReq) -> Result<proto::Meta2, String> {
        if crate::adopt::draining() {
            return Err("pty host is draining".to_string());
        }
        if ctx.quitting() {
            return Err("pty host is shutting down".to_string());
        }
        let defaulted = req.shell.is_none();
        let shell = req.shell.clone().unwrap_or_else(shell::default_shell);
        let resume_dir = match &req.claude_resume {
            Some(cr) => {
                let launch = crate::dormant::read_policy(&ctx.opts.data).claude_launch;
                let dir = resume_config_dir(&req, &launch);
                crate::dormant::spawn_resume_ok(ctx, &shell, cr, dir.as_deref())?;
                dir
            }
            None => None,
        };
        let uid = new_uid()?;
        let dir = ctx.sessions_dir().join(&uid);
        std::fs::create_dir_all(&dir).map_err(|e| format!("failed to start {shell}: {e}"))?;
        let args = match &req.args {
            ArgsSpec::Default => {
                let integrated = if req.integration {
                    crate::cwd::integration_args(&shell, &dir)
                } else {
                    None
                };
                Argv::List(integrated.unwrap_or_else(|| shell::default_args(&shell, defaulted)))
            }
            ArgsSpec::List(list) => Argv::List(list.clone()),
            ArgsSpec::Line(line) => Argv::Line(line.clone()),
        };
        let mut pty = PtyReq {
            file: shell.clone(),
            args,
            cwd: req.cwd.clone(),
            env: shell::build_env(&req.env, &uid, ctx.opts.test_path.as_deref()),
            cols: req.cols,
            rows: req.rows,
        };
        shell::add_shell_env(&mut pty.env, &shell);
        let parts = match (ctx.spawner)(&pty) {
            Ok(p) => p,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(format!("failed to start {shell}: {e}"));
            }
        };
        let id = lock(&self.inner).alloc();
        let next = self.next_value();
        self.save_state(next);
        let now = now_ms();
        let meta = SessionMeta {
            v: 1,
            uid: uid.clone(),
            id: id.clone(),
            created_at: now,
            started_at: now,
            title: req
                .title
                .clone()
                .unwrap_or_else(|| shell::shell_title(&shell)),
            title_set: req.user_title && req.title.is_some(),
            shell: shell.clone(),
            args: req.args.to_value(),
            cwd: req.cwd.clone(),
            cwd_now: None,
            cols: req.cols,
            rows: req.rows,
            profile: req.profile.as_str().to_string(),
            mirror_window_id: req.mirror_window_id.clone(),
            pid: parts.proc.pid(),
            holder: Some(ctx.holder.clone()),
            ..SessionMeta::default()
        };
        let mut st = State::new(meta, Backend::None, true, true);
        let mut vt = Vt::new(req.cols, req.rows, HISTORY_LINES);
        if ctx.opts.test_panic_vt.as_deref() == Some(id.as_str()) {
            vt.set_test_panic();
        }
        st.vt = Some(vt);
        let sess = Session::new(dir.clone(), st);
        // The first meta.json is written here, before anyone can reach the session or the spawn is
        // answered. Through the store queue it could still be waiting when the host is killed (many
        // spawns at once on a slow disk), and the next boot skips a session folder without meta.json:
        // the terminal would vanish instead of coming back dormant.
        let first = serde_json::to_vec(&sess.lock().meta).map_err(|e| e.to_string());
        if let Err(e) = first.and_then(|bytes| atomic_write(&dir.join(META_FILE), &bytes)) {
            ctx.log.warn(&format!(
                "pty {id}: could not write its first meta.json: {e}"
            ));
        }
        lock(&self.inner).sessions.push(Arc::clone(&sess));
        // Before the reader starts: its first output announces the pid on pipe v1.
        if cfg!(windows) {
            sess.hide_v1_pid(ctx);
        }
        // The seed and its marker, before the shell's first output (C8.6). On Windows, blank
        // lines push them into the scrollback before ConPTY's first `ESC[2J`.
        let seed = crate::seed::seed_text(
            req.seed.as_deref().unwrap_or(""),
            req.seed_marker.as_deref().unwrap_or(""),
            if cfg!(windows) { req.rows } else { 0 },
        );
        if !seed.is_empty() {
            sess.push(ctx, &seed);
            // A title in the seed is the other terminal's.
            let mut g = sess.lock();
            if g.clear_program_title() {
                sess.meta_event(ctx, &mut g, false);
            }
        }
        // Output counts from here for the typed lines (the seed is no prompt).
        let spawned_at = SystemTime::now();
        if let Err(e) = sess.attach_pty(ctx, parts) {
            // As before the early write: a session that never ran leaves no record for the next boot.
            let _ = std::fs::remove_file(dir.join(META_FILE));
            return Err(e);
        }
        {
            let mut g = sess.lock();
            sess.write_meta(ctx, &mut g);
        }
        ctx.log.info(&format!(
            "pty {id} started: {shell}{} in {}",
            sess.lock()
                .meta
                .pid
                .map(|p| format!(" (pid {p})"))
                .unwrap_or_default(),
            req.cwd
        ));
        if let Some(cr) = &req.claude_resume {
            let st = crate::claude::ClaudeState {
                running: true,
                session_id: Some(cr.session_id.clone()),
                source: "profile",
                args: cr.args.clone(),
                cwd: Some(PathBuf::from(&req.cwd)),
                config_dir: resume_dir,
                resume_waiting: false,
            };
            self.start_resume(ctx, &sess, &shell, cr, &st, spawned_at);
        } else if req.profile == Profile::Claude {
            self.start_claude(ctx, &sess, &shell, &req.cwd);
        }
        Ok(sess.meta2())
    }

    /// `spawn {claudeResume}` (C8.6): `meta.claude` names the conversation, and its resume line
    /// is typed once the prompt is ready.
    fn start_resume(
        &self,
        ctx: &Arc<Ctx>,
        sess: &Arc<Session>,
        shell: &str,
        cr: &ClaudeResume,
        st: &crate::claude::ClaudeState,
        spawned_at: SystemTime,
    ) {
        let kind = crate::claude::shell_kind(shell);
        let how = crate::claude::Resume {
            cmd: &cr.cmd,
            fork: cr.fork,
            from_path: cr.from_path.as_deref(),
            // A new shell: started with the conversation's `envAdd`.
            env: &[],
        };
        let Some(line) = crate::claude::resume_line(kind, st, &how, &sess.dir, &ctx.exe) else {
            ctx.log
                .warn(&format!("pty {}: cannot resume Claude here", sess.sid));
            return;
        };
        {
            let mut g = sess.lock();
            g.meta.claude = Some(crate::claude::to_json(st, now_ms()));
            sess.write_meta(ctx, &mut g);
        }
        let id = (!cr.fork).then_some(cr.session_id.as_str());
        crate::dormant::remember_resume(&sess.dir, id);
        crate::dormant::type_when_ready(ctx, &sess.sid, line, &sess.dir, spawned_at);
    }

    /// The Claude profile (§4.8): settings file, start line typed when the prompt is ready.
    fn start_claude(&self, ctx: &Arc<Ctx>, sess: &Arc<Session>, shell: &str, cwd: &str) {
        let kind = crate::claude::shell_kind(shell);
        let spawned_at = SystemTime::now();
        match crate::claude::profile_line(kind, &sess.dir, &ctx.exe) {
            Ok((line, id)) => {
                let st = crate::claude::ClaudeState {
                    running: true,
                    session_id: Some(id),
                    source: "profile",
                    args: Vec::new(),
                    cwd: Some(PathBuf::from(cwd)),
                    config_dir: None,
                    resume_waiting: false,
                };
                let mut g = sess.lock();
                g.meta.claude = Some(crate::claude::to_json(&st, now_ms()));
                sess.write_meta(ctx, &mut g);
                drop(g);
                crate::dormant::type_when_ready(ctx, &sess.sid, line, &sess.dir, spawned_at);
            }
            Err(e) => ctx
                .log
                .warn(&format!("pty {}: cannot start Claude: {e}", sess.sid)),
        }
    }

    /// Starts a dormant session's shell again (§5.3 steps 3–4) in `cwd`, with `env_add` (the
    /// `CLAUDE_CONFIG_DIR` of its conversation, C8.3).
    pub(crate) fn respawn(
        &self,
        ctx: &Arc<Ctx>,
        sid: &str,
        cwd: &Path,
        env_add: Vec<(String, String)>,
    ) -> Result<proto::Meta2, String> {
        if crate::adopt::draining() {
            return Err("pty host is draining".to_string());
        }
        if ctx.quitting() {
            return Err("pty host is shutting down".to_string());
        }
        let sess = self
            .find(sid)
            .ok_or_else(|| format!("no such session: {sid}"))?;
        sess.ensure_loaded(ctx);
        let (shell, args_v, cols, rows) = {
            let st = sess.lock();
            if st.live() {
                return Err("terminal is not dormant".to_string());
            }
            (
                st.meta.shell.clone(),
                st.meta.args.clone(),
                st.meta.cols,
                st.meta.rows,
            )
        };
        let defaulted = args_v.is_null() && shell == shell::default_shell();
        let args = match shell::restore_args(&shell, &args_v) {
            ArgsSpec::List(list) => list,
            _ => crate::cwd::integration_args(&shell, &sess.dir)
                .unwrap_or_else(|| shell::default_args(&shell, defaulted)),
        };
        let mut pty = PtyReq {
            file: shell.clone(),
            args: Argv::List(args),
            cwd: cwd.to_string_lossy().into_owned(),
            env: shell::build_env(
                &EnvSpec::Fresh(env_add),
                &sess.uid,
                ctx.opts.test_path.as_deref(),
            ),
            cols,
            rows,
        };
        shell::add_shell_env(&mut pty.env, &shell);
        let parts = (ctx.spawner)(&pty).map_err(|e| format!("failed to start {shell}: {e}"))?;
        let pid = parts.proc.pid();
        let now = now_ms();
        {
            let mut g = sess.lock();
            let st = &mut *g;
            st.restored = Some(proto::Restored {
                ended_at: st.meta.ended_at.unwrap_or(0),
                at: now,
                reason: st
                    .meta
                    .end_reason
                    .clone()
                    .unwrap_or_else(|| "crash".to_string()),
            });
            st.meta.pid = pid;
            st.meta.started_at = now;
            st.meta.exited = false;
            st.meta.exit_code = None;
            st.meta.signal = None;
            st.meta.end_reason = None;
            st.meta.ended_at = None;
            st.meta.restore_count = st.meta.restore_count.saturating_add(1);
            st.meta.holder = Some(ctx.holder.clone());
            st.meta.proxy_of = None;
            st.meta.clean_end = false;
            st.dormant = None;
            st.exited_at = None;
            st.removed = false;
            st.persist = true;
            st.clear_program_title();
            if st.vt.is_none() {
                st.vt = Some(Vt::new(cols, rows, HISTORY_LINES));
            }
        }
        sess.attach_pty(ctx, parts)?;
        {
            let mut g = sess.lock();
            sess.write_meta(ctx, &mut g);
            sess.meta_event(ctx, &mut g, true);
            if let Some(p) = pid {
                let line = session::pid_line(sid, p);
                ctx.hub.emit(Some(&line), Some(&line), None);
            }
        }
        ctx.log
            .info(&format!("pty {sid} restored: {shell} in {}", cwd.display()));
        Ok(sess.meta2())
    }

    // --------------------------------------------------------------------------------------------
    // Sessions from disk and from upstream hosts
    // --------------------------------------------------------------------------------------------

    /// A dormant or exited session read from disk; loaded lazily (§4.3).
    pub(crate) fn insert_loaded(&self, meta: SessionMeta) {
        let dir = self.data.join("sessions").join(&meta.uid);
        if meta.uid.is_empty() || id_number(&meta.id).is_none() {
            return;
        }
        let mut g = lock(&self.inner);
        if g.sessions
            .iter()
            .any(|s| s.sid == meta.id || s.uid == meta.uid)
        {
            return;
        }
        g.bump(&meta.id);
        let dormant = crate::dormant::dormant_of(&meta, &dir);
        let real = matches!(meta.end_reason.as_deref(), Some("exit") | Some("killed"));
        let exited_at = (meta.exited && real).then(|| meta.ended_at.unwrap_or(meta.last_output_at));
        let mut st = State::new(meta, Backend::None, true, false);
        st.dormant = dormant;
        st.exited_at = exited_at;
        g.sessions.push(Session::new(dir, st));
    }

    /// A session proxied from an upstream host (§6.4/§6.5); returns its local id.
    pub(crate) fn insert_proxied(
        &self,
        ctx: &Arc<Ctx>,
        m: proto::Meta1,
        up: Upstream,
        seed_ring: &str,
        seed_vt: Option<&proto::Snapshot>,
        seq: u64,
    ) -> String {
        let node = up.kind() == "node";
        let reused = if node {
            crate::adopt::reusable(ctx, &up, m.created_at).map(|(uid, _)| uid)
        } else {
            None
        };
        let uid = match reused.map_or_else(new_uid, Ok) {
            Ok(u) => u,
            Err(_) => format!(
                "{:032x}",
                (u128::from(now_ms()) << 32) | u128::from(std::process::id())
            ),
        };
        let local = lock(&self.inner).claim_id(&m.id, m.created_at);
        let dir = ctx.sessions_dir().join(&uid);
        if node {
            let _ = std::fs::create_dir_all(&dir);
        }
        let (host_pid, host_start) = up.host_process();
        let conpty = up.conpty;
        let now = now_ms();
        let holder = if node {
            Holder {
                kind: "node".to_string(),
                pid: host_pid,
                pid_start: host_start,
                version: String::new(),
                boot_id: ctx.boot_id.clone(),
            }
        } else {
            ctx.holder.clone()
        };
        let start = seq.saturating_sub(seed_ring.len() as u64);
        let meta = SessionMeta {
            v: 1,
            uid,
            id: local.clone(),
            created_at: m.created_at,
            started_at: m.created_at,
            title: m.title.clone(),
            shell: m.shell.clone(),
            args: Value::Null,
            cwd: m.cwd.clone(),
            cols: m.cols,
            rows: m.rows,
            profile: "shell".to_string(),
            mirror_window_id: m.mirror_window_id.clone(),
            pid: m.pid,
            exited: m.exited,
            exit_code: m.exit_code,
            end_reason: m.exited.then(|| "exit".to_string()),
            ended_at: m.exited.then_some(now),
            seq,
            last_output_at: now,
            holder: Some(holder),
            proxy_of: Some(ProxyOf {
                kind: up.kind().to_string(),
                sid: up.sid.clone(),
            }),
            ..SessionMeta::default()
        };
        let backend = if m.exited {
            Backend::None
        } else {
            Backend::Proxy(up)
        };
        let mut st = State::new(meta, backend, node, true);
        // The upstream's ConPTY (no reply gate here: the upstream host keeps its own).
        st.conpty = conpty;
        st.ring = crate::ring::Ring::new(start);
        st.ring.push(seed_ring);
        let mut vt = Vt::new(m.cols, m.rows, HISTORY_LINES);
        match seed_vt {
            Some(s) => vt.feed(s.vt.as_bytes()),
            None => {
                let seed = seed_ring.as_bytes();
                let head = if node { node_seed_head(seed) } else { 0 };
                vt.feed(seed.get(head..).unwrap_or_default());
                if node_seed_hides_cursor(node, seed_ring) {
                    vt.feed(b"\x1b[?25l");
                }
            }
        }
        let _ = vt.take_replies();
        st.vt = Some(vt);
        if m.exited {
            st.exited_at = Some(now);
        }
        if node && ctx.store.history() && !seed_ring.is_empty() {
            st.seg = seed_ring.as_bytes().to_vec();
            st.seg_start = start;
            st.seg_opened = Some(Instant::now());
        }
        let sess = Session::new(dir, st);
        lock(&self.inner).sessions.push(Arc::clone(&sess));
        let mut g = sess.lock();
        sess.write_meta(ctx, &mut g);
        sess.meta_event(ctx, &mut g, false);
        local
    }

    // --------------------------------------------------------------------------------------------
    // Output, input, meta
    // --------------------------------------------------------------------------------------------

    pub(crate) fn push_output(&self, sid: &str, bytes: &[u8]) {
        let (Some(ctx), Some(sess)) = (self.ctx(), self.find_any(sid)) else {
            return;
        };
        let text = String::from_utf8_lossy(bytes);
        sess.push(&ctx, &text);
    }

    pub(crate) fn type_text(&self, sid: &str, text: &str) -> Result<(), String> {
        let ctx = self
            .ctx()
            .ok_or_else(|| "pty host is shutting down".to_string())?;
        let sess = self
            .find(sid)
            .ok_or_else(|| format!("no such session: {sid}"))?;
        sess.input(&ctx, text)
    }

    pub(crate) fn update_meta(&self, sid: &str, u: MetaUpdate) {
        let (Some(ctx), Some(sess)) = (self.ctx(), self.find_any(sid)) else {
            return;
        };
        let mut g = sess.lock();
        let st = &mut *g;
        let mut v1 = false;
        let mut write = false;
        let mut new_pid = None;
        if let Some(t) = u.title {
            if t != st.meta.title {
                st.meta.title = t;
                v1 = true;
                write = true;
            }
        }
        let cols = u.cols.unwrap_or(st.meta.cols);
        let rows = u.rows.unwrap_or(st.meta.rows);
        if (cols, rows) != (st.meta.cols, st.meta.rows) {
            st.meta.cols = cols;
            st.meta.rows = rows;
            if let Some(vt) = st.vt.as_mut() {
                vt.resize(cols, rows);
            }
            v1 = true;
        }
        if let Some(p) = u.pid {
            if st.meta.pid != Some(p) {
                if st.meta.pid.is_none() {
                    new_pid = Some(p);
                }
                st.meta.pid = Some(p);
                write = true;
            }
        }
        if let Some(m) = u.mirror_window_id {
            if m != st.meta.mirror_window_id {
                st.meta.mirror_window_id = m;
                v1 = true;
            }
        }
        if let Some(r) = u.end_reason {
            st.meta.end_reason = r;
            write = true;
        }
        if let Some(e) = u.ended_at {
            st.meta.ended_at = e;
            write = true;
        }
        if let Some(c) = u.claude {
            if c != st.meta.claude {
                st.meta.claude = c;
                write = true;
            }
        }
        st.claude_stopped();
        if let Some(c) = u.cwd_now {
            if st.meta.cwd_now.as_deref() != Some(c.as_str()) {
                st.meta.cwd_now = Some(c);
                st.cwd_now_at = now_ms();
                write = true;
            }
        }
        if st.dormant.is_some() {
            st.dormant = crate::dormant::dormant_of(&st.meta, &sess.dir);
        }
        if write {
            sess.write_meta(&ctx, st);
        }
        if let Some(p) = new_pid {
            sess.flush_pending(&ctx, st);
            let line = session::pid_line(sid, p);
            ctx.hub.emit(Some(&line), Some(&line), None);
        }
        sess.meta_event(&ctx, st, v1);
    }

    // --------------------------------------------------------------------------------------------
    // Exit, kill, remove, prune
    // --------------------------------------------------------------------------------------------

    /// The exit watcher of a PTY session.
    pub(crate) fn on_exit(
        &self,
        ctx: &Arc<Ctx>,
        sess: &Arc<Session>,
        code: Option<i32>,
        signal: Option<i32>,
    ) {
        let removed = sess.lock().removed;
        let reason = if removed { "killed" } else { "exit" };
        let code_text = code.map_or_else(|| "null".to_string(), |c| c.to_string());
        ctx.log
            .info(&format!("pty {} exited ({code_text})", sess.sid));
        let real = sess.record_exit(ctx, code, signal, reason);
        self.after_exit(ctx, sess, real);
    }

    /// An exit reported by an upstream host (`exit`) or a lost one (`crash`).
    pub(crate) fn mark_exited(
        &self,
        sid: &str,
        code: Option<i32>,
        signal: Option<i32>,
        reason: &str,
    ) {
        let (Some(ctx), Some(sess)) = (self.ctx(), self.find_any(sid)) else {
            return;
        };
        let removed = sess.lock().removed;
        let reason = if removed && reason == "exit" {
            "killed"
        } else {
            reason
        };
        let real = sess.record_exit(&ctx, code, signal, reason);
        self.after_exit(&ctx, &sess, real);
    }

    fn after_exit(&self, ctx: &Arc<Ctx>, sess: &Arc<Session>, real: bool) {
        let removed = sess.lock().removed;
        if removed {
            lock(&self.inner).dying.retain(|s| !Arc::ptr_eq(s, sess));
            ctx.store.push(Job::Remove {
                dir: sess.dir.clone(),
            });
            return;
        }
        if !real {
            return;
        }
        let me = Arc::clone(sess);
        let ctx2 = Arc::clone(ctx);
        ctx.rt.spawn(async move {
            tokio::time::sleep(COMMIT_DELAY).await;
            if me.commit_exit(&ctx2) {
                ctx2.reg.prune(&ctx2);
            }
        });
    }

    /// v1 `kill`: the session leaves the list at once; a running process is ended and its
    /// `exit` follows. A dormant or exited session is removed with its folder.
    pub(crate) fn kill(&self, ctx: &Arc<Ctx>, sid: &str) -> Result<(), String> {
        let sess = {
            let mut g = lock(&self.inner);
            let i = g
                .sessions
                .iter()
                .position(|s| s.sid == sid)
                .ok_or_else(|| format!("no such session: {sid}"))?;
            g.sessions.remove(i)
        };
        let (pty, up) = {
            let mut st = sess.lock();
            st.removed = true;
            if st.live() {
                match std::mem::replace(&mut st.backend, Backend::None) {
                    Backend::Pty(p) => {
                        st.backend = Backend::Pty(Arc::clone(&p));
                        (Some(p), None)
                    }
                    Backend::Proxy(up) => (None, Some(up)),
                    Backend::None => (None, None),
                }
            } else {
                (None, None)
            }
        };
        ctx.log.info(&format!("pty {sid} removed"));
        if let Some(p) = pty {
            lock(&self.inner).dying.push(Arc::clone(&sess));
            p.kill(&ctx.exe);
        } else if let Some(up) = up {
            lock(&self.inner).dying.push(Arc::clone(&sess));
            if let Err(e) = up.kill() {
                ctx.log
                    .warn(&format!("pty {sid}: upstream kill failed: {e}"));
                // No exit will come from that host: end it here.
                let real = sess.record_exit(ctx, None, None, "killed");
                self.after_exit(ctx, &sess, real);
            }
        } else {
            ctx.store.push(Job::Remove {
                dir: sess.dir.clone(),
            });
        }
        Ok(())
    }

    /// Drops a session (upstream `removed`, released to an adopter, GC). `removed` is emitted.
    pub(crate) fn remove(&self, sid: &str, delete_dir: bool) {
        let sess = {
            let mut g = lock(&self.inner);
            let found = g.sessions.iter().position(|s| s.sid == sid);
            found.map(|i| g.sessions.remove(i))
        };
        let Some(sess) = sess else {
            return;
        };
        let Some(ctx) = self.ctx() else {
            return;
        };
        let pty = {
            let mut st = sess.lock();
            st.removed = true;
            sess.flush_pending(&ctx, &mut st);
            match &st.backend {
                Backend::Pty(p) if st.live() => Some(Arc::clone(p)),
                _ => None,
            }
        };
        if let Some(p) = pty {
            lock(&self.inner).dying.push(Arc::clone(&sess));
            p.kill(&ctx.exe);
        }
        let line = session::removed_line(sid);
        ctx.hub.emit(Some(&line), Some(&line), None);
        let dir = sess.dir.clone();
        ctx.store.push(if delete_dir {
            Job::Remove { dir }
        } else {
            Job::Close { dir }
        });
    }

    /// MAX_EXITED: the oldest real exits beyond 32 go (`removed`, folder deleted).
    pub(crate) fn prune(&self, ctx: &Arc<Ctx>) {
        let mut exited: Vec<(u64, String)> = self
            .all()
            .iter()
            .filter_map(|s| {
                let st = s.lock();
                st.exited_at.map(|at| (at, s.sid.clone()))
            })
            .collect();
        if exited.len() <= MAX_EXITED {
            return;
        }
        exited.sort();
        let excess = exited.len() - MAX_EXITED;
        for (_, sid) in exited.into_iter().take(excess) {
            ctx.log.info(&format!(
                "pty {sid} pruned (exited; more than {MAX_EXITED} exited sessions)"
            ));
            self.remove(&sid, true);
        }
    }

    // --------------------------------------------------------------------------------------------
    // Checkpoints, scans, GC
    // --------------------------------------------------------------------------------------------

    /// Flushes every held session's log, meta and snapshot, then fsyncs (end-session and
    /// shutdown: at most 3 s). False when the store did not finish in time.
    pub(crate) fn checkpoint_all(&self, ctx: &Arc<Ctx>) -> bool {
        self.checkpoint_within(ctx, Duration::from_secs(3))
    }

    /// [`Registry::checkpoint_all`] waiting at most `wait` for the store (the `checkpoint` op).
    pub(crate) fn checkpoint_within(&self, ctx: &Arc<Ctx>, wait: Duration) -> bool {
        for s in self.all() {
            session::checkpoint(&s, ctx, true);
        }
        let full = ctx.ending.load(Ordering::SeqCst) != 0;
        let done = ctx.store.flush(full, wait);
        if !done {
            let secs = wait.as_secs();
            ctx.log
                .warn(&format!("checkpoint: the store did not finish in {secs} s"));
        }
        done
    }

    /// The periodic checkpoint (every 30 s, §4.3).
    pub(crate) fn checkpoint_some(&self, ctx: &Arc<Ctx>) {
        for s in self.all() {
            session::checkpoint(&s, ctx, false);
        }
    }

    /// The 1 s maintenance tick (idle segments, VT unload).
    pub(crate) fn maintain(&self, ctx: &Arc<Ctx>) {
        for s in self.all() {
            session::maintain(&s, ctx);
        }
    }

    /// Had any session output or input at or after `at` (the previous scan check, §4.8)?
    pub(crate) fn active_since(&self, at: Instant) -> bool {
        self.all().iter().any(|s| s.lock().last_activity >= at)
    }

    /// The checkpoint scan of live sessions (§4.7/§4.8): busy, Claude and `cwdNow`.
    pub(crate) fn scan(&self, ctx: &Arc<Ctx>) {
        let live: Vec<(Arc<Session>, u32, String)> = self
            .all()
            .into_iter()
            .filter_map(|s| {
                let (pid, shell) = {
                    let st = s.lock();
                    if !st.live() {
                        return None;
                    }
                    (st.meta.pid?, st.meta.shell.clone())
                };
                Some((s, pid, shell))
            })
            .collect();
        if live.is_empty() {
            return;
        }
        let Ok(table) = crate::procs::snapshot() else {
            return;
        };
        let now = now_ms();
        // While the session is ending, a Claude that is gone stays "running": claude::end_state
        // applies the sticky rule (§4.8, R17), which this scan must not overwrite.
        let ending = ctx.ending.load(Ordering::SeqCst) != 0;
        for (s, pid, shell) in live {
            let (busy, _) = crate::procs::busy_of(&table, pid, &shell);
            let found = crate::claude::detect(&table, pid, &s.dir);
            let cwd = crate::cwd::scan_cwd(&s.dir, Some(pid), &shell);
            let mut g = s.lock();
            let st = &mut *g;
            st.activity = false;
            let mut changed = false;
            let mut write = false;
            if busy != st.busy {
                st.busy = busy;
                changed = true;
            }
            let prev = st.meta.claude.as_ref().and_then(crate::claude::from_json);
            let next = match (found, prev) {
                (Some(mut f), p) => {
                    // Found again: the config folder known for its conversation stays.
                    if f.config_dir.is_none() {
                        f.config_dir = p
                            .filter(|p| p.session_id == f.session_id)
                            .and_then(|p| p.config_dir);
                    }
                    Some(f)
                }
                (None, Some(p)) if p.running => {
                    let fresh_profile = p.source == "profile"
                        && now.saturating_sub(st.meta.started_at) < PROFILE_GRACE_MS;
                    Some(crate::claude::ClaudeState {
                        running: ending || fresh_profile,
                        ..p
                    })
                }
                (None, p) => p,
            };
            let differs = |a: &Option<crate::claude::ClaudeState>, b: &Option<Value>| {
                let b = b.as_ref().and_then(crate::claude::from_json);
                match (a, &b) {
                    (Some(x), Some(y)) => {
                        x.running != y.running
                            || x.session_id != y.session_id
                            || x.cwd != y.cwd
                            || x.config_dir != y.config_dir
                            || x.resume_waiting != y.resume_waiting
                    }
                    (None, None) => false,
                    _ => true,
                }
            };
            if differs(&next, &st.meta.claude) {
                st.meta.claude = next.as_ref().map(|c| crate::claude::to_json(c, now));
                changed = true;
                write = true;
            }
            if st.claude_stopped() {
                changed = true;
            }
            if let Some((dir, at)) = cwd {
                if at > st.cwd_now_at && st.meta.cwd_now.as_deref() != Some(dir.as_str()) {
                    st.meta.cwd_now = Some(dir);
                    st.cwd_now_at = at;
                    changed = true;
                    write = true;
                }
            }
            if write {
                s.write_meta(ctx, st);
            }
            if changed {
                s.meta_event(ctx, st, false);
            }
        }
    }

    /// Wakes the GC thread (after a rotation).
    pub(crate) fn kick_gc(&self) {
        if let Some(tx) = lock(&self.gc_kick).as_ref() {
            let _ = tx.send(());
        }
    }

    pub(crate) fn set_gc_kick(&self, tx: std::sync::mpsc::Sender<()>) {
        *lock(&self.gc_kick) = Some(tx);
    }

    /// GC (§4.3): orphan folders, history off, the dormant cap, then the 1 GiB total cap:
    /// exited, then dormant (oldest `lastOutputAt` first), then inactive logs of live sessions.
    /// Only sessions of this registry are candidates; live sessions are never removed.
    pub(crate) fn gc(&self, ctx: &Arc<Ctx>) {
        let root = ctx.sessions_dir();
        let known: HashSet<String> = {
            let g = lock(&self.inner);
            g.sessions
                .iter()
                .chain(g.dying.iter())
                .map(|s| s.uid.clone())
                .collect()
        };
        if let Ok(entries) = std::fs::read_dir(&root) {
            for e in entries.flatten() {
                let path = e.path();
                let name = e.file_name().to_string_lossy().into_owned();
                if !path.is_dir() || known.contains(&name) {
                    continue;
                }
                let readable = std::fs::read_to_string(path.join(crate::store::META_FILE))
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                    .is_some();
                let old = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age >= ORPHAN_AGE);
                if !readable && old {
                    ctx.log
                        .info(&format!("gc: removing the unfinished folder {name}"));
                    let _ = std::fs::remove_dir_all(&path);
                }
            }
        }
        struct Cand {
            sid: String,
            dir: PathBuf,
            class: u8,
            last: u64,
            ended: u64,
            persist: bool,
        }
        let cands: Vec<Cand> = self
            .all()
            .iter()
            .map(|s| {
                let st = s.lock();
                let class = if st.live() {
                    2
                } else if st.dormant.is_some() {
                    1
                } else {
                    0
                };
                Cand {
                    sid: s.sid.clone(),
                    dir: s.dir.clone(),
                    class,
                    last: st.meta.last_output_at,
                    ended: st.meta.ended_at.unwrap_or(st.meta.last_output_at),
                    persist: st.persist,
                }
            })
            .collect();
        if !ctx.store.history() {
            for c in cands.iter().filter(|c| c.persist) {
                ctx.store.push(Job::DropHistory { dir: c.dir.clone() });
            }
        }
        // Dormant cap: 64 sessions, none older than 30 days.
        let now = now_ms();
        let mut dormant: Vec<&Cand> = cands.iter().filter(|c| c.class == 1).collect();
        dormant.sort_by_key(|c| std::cmp::Reverse(c.last));
        let mut gone: HashSet<String> = HashSet::new();
        for (i, c) in dormant.iter().enumerate() {
            if i >= DORMANT_CAP || now.saturating_sub(c.ended) > DORMANT_MAX_AGE_MS {
                ctx.log
                    .info(&format!("gc: dormant {} removed (cap)", c.sid));
                self.remove(&c.sid, true);
                gone.insert(c.sid.clone());
            }
        }
        // Total cap.
        let mut total: u64 = std::fs::read_dir(&root)
            .map(|it| {
                it.flatten()
                    .map(|e| crate::store::dir_size(&e.path()))
                    .sum()
            })
            .unwrap_or(0);
        for c in &cands {
            if gone.contains(&c.sid) {
                total = total.saturating_sub(crate::store::dir_size(&c.dir));
            }
        }
        if total <= ctx.opts.total_cap {
            return;
        }
        let mut order: Vec<&Cand> = cands.iter().filter(|c| !gone.contains(&c.sid)).collect();
        order.sort_by_key(|c| (c.class, c.last));
        for c in order {
            if total <= ctx.opts.total_cap {
                break;
            }
            if c.class < 2 {
                let size = crate::store::dir_size(&c.dir);
                ctx.log
                    .info(&format!("gc: {} removed (storage cap)", c.sid));
                self.remove(&c.sid, true);
                total = total.saturating_sub(size);
            } else if c.persist {
                let inactive = crate::store::LOG_FILES
                    .iter()
                    .map(|f| c.dir.join(f))
                    .filter_map(|p| std::fs::metadata(p).ok())
                    .map(|m| m.len())
                    .min()
                    .unwrap_or(0);
                ctx.store.push(Job::DropInactive { dir: c.dir.clone() });
                total = total.saturating_sub(inactive);
            }
        }
    }

    /// Counts for `status`: (sessions, live, dormant, poisoned VTs).
    pub(crate) fn counts(&self) -> (usize, usize, usize, usize) {
        let all = self.all();
        let mut live = 0;
        let mut dormant = 0;
        let mut poisoned = 0;
        for s in &all {
            let st = s.lock();
            if st.live() {
                live += 1;
            }
            if st.dormant.is_some() {
                dormant += 1;
            }
            if st.vt.as_ref().is_some_and(Vt::poisoned) {
                poisoned += 1;
            }
        }
        (all.len(), live, dormant, poisoned)
    }

    /// Ends every live session (shutdown, §3.1-8): processes are killed; with `delete`, every
    /// folder is removed too.
    pub(crate) fn shutdown_all(&self, ctx: &Arc<Ctx>, delete: bool) {
        let all: Vec<Arc<Session>> = {
            let mut g = lock(&self.inner);
            let mut v = std::mem::take(&mut g.sessions);
            v.append(&mut g.dying);
            v
        };
        for s in &all {
            let (pty, up) = {
                let mut st = s.lock();
                st.removed = delete;
                s.close_segment(ctx, &mut st);
                if st.live() {
                    match std::mem::replace(&mut st.backend, Backend::None) {
                        Backend::Pty(p) => {
                            st.backend = Backend::Pty(Arc::clone(&p));
                            (Some(p), None)
                        }
                        // §6.10-1: ending all terminals also ends the ones this host proxies.
                        Backend::Proxy(up) if delete => (None, Some(up)),
                        other => {
                            st.backend = other;
                            (None, None)
                        }
                    }
                } else {
                    (None, None)
                }
            };
            if let Some(p) = pty {
                p.kill(&ctx.exe);
            }
            if let Some(up) = up {
                if let Err(e) = up.kill() {
                    ctx.log
                        .warn(&format!("shutdown: upstream kill of {} failed: {e}", s.sid));
                }
            }
            if delete {
                ctx.store.push(Job::Remove { dir: s.dir.clone() });
            } else {
                let mut st = s.lock();
                st.meta.checkpoint_at = now_ms();
                st.meta.clean_end = true;
                s.write_meta(ctx, &mut st);
            }
        }
        if !ctx.store.flush(false, Duration::from_secs(3)) {
            ctx.log.warn("shutdown: the store did not finish in 3 s");
        }
    }
}

// ------------------------------------------------------------------------------------------------
// Store hooks
// ------------------------------------------------------------------------------------------------

pub(crate) struct Hooks(pub Weak<Ctx>);

impl StoreHooks for Hooks {
    fn snapshot_bytes(&self, uid: &str) -> Option<Vec<u8>> {
        let ctx = self.0.upgrade()?;
        let s = ctx.reg.find_uid(uid)?;
        let mut st = s.lock();
        st.snap_seq = st.ring.end();
        st.snap_at = Instant::now();
        st.snapshot_file()
    }

    fn logs_changed(&self, uid: &str, logs: Vec<LogRef>) -> Option<Vec<u8>> {
        let ctx = self.0.upgrade()?;
        let s = ctx.reg.find_uid(uid)?;
        let mut st = s.lock();
        st.meta.logs = logs;
        st.meta.seq = st.ring.end();
        serde_json::to_vec(&st.meta).ok()
    }

    fn failed(&self, uid: &str, err: &str) {
        let Some(ctx) = self.0.upgrade() else {
            return;
        };
        let sid = ctx.reg.find_uid(uid).map(|s| {
            let mut st = s.lock();
            st.seg.clear();
            st.seg_opened = None;
            s.sid.clone()
        });
        ctx.log.error(&format!(
            "store: persistence off for {}: {err}",
            sid.unwrap_or_else(|| uid.to_string())
        ));
    }

    fn rotated(&self) {
        if let Some(ctx) = self.0.upgrade() {
            ctx.reg.kick_gc();
        }
    }
}

/// `ready.sessions` / `list.sessions` as JSON text, in registry order.
pub(crate) fn sessions_json(ctx: &Ctx, v2: bool) -> String {
    let parts: Vec<String> = ctx
        .reg
        .all()
        .iter()
        .map(|s| {
            if v2 {
                serde_json::to_string(&s.meta2())
            } else {
                serde_json::to_string(&s.meta1())
            }
            .unwrap_or_else(|_| "null".to_string())
        })
        .collect();
    format!("[{}]", parts.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(id: &str, uid: &str) -> SessionMeta {
        SessionMeta {
            v: 1,
            uid: uid.to_string(),
            id: id.to_string(),
            shell: "bash".to_string(),
            cols: 80,
            rows: 24,
            profile: "shell".to_string(),
            ..SessionMeta::default()
        }
    }

    #[test]
    fn node_seed_without_dectcem_hides_the_cursor_on_windows() {
        let frames = "\x1b[4;10Hword3\x1b[4;10Hword4";
        assert_eq!(node_seed_hides_cursor(true, frames), cfg!(windows));
        // A ptyd seed comes with a snapshot; an empty ring painted nothing.
        assert!(!node_seed_hides_cursor(false, frames));
        assert!(!node_seed_hides_cursor(true, ""));
        // ConPTY's hide, a frame painted with a visible cursor, a newer Node host's preamble.
        assert!(!node_seed_hides_cursor(true, "a\x1b[25lb"));
        assert!(!node_seed_hides_cursor(true, "a\x1b[?25h"));
        assert!(!node_seed_hides_cursor(true, "\x1b[?25la"));
    }

    #[test]
    fn node_seed_head_skips_a_cut_sequence_of_a_wrapped_ring() {
        let wrapped = |head: &str| format!("{head}{}", "x".repeat(NODE_RING_WRAPPED));
        let cut = |head: &str| node_seed_head(wrapped(head).as_bytes());
        assert_eq!(cut("135;255;0me\x1b[4;28Hx"), 11);
        assert_eq!(cut("tle\x07rest\r\nnext"), 10);
        assert_eq!(cut("\x1b[mabc"), 0);
        // A ring that did not wrap holds the session's first byte: nothing is cut.
        assert_eq!(node_seed_head(b"Last login: today\r\n\x1b[1m$ "), 0);
        // Neither ESC nor a line feed near the head: keep it all.
        assert_eq!(cut(""), 0);
    }

    #[test]
    fn meta_json_key_order() {
        let text = serde_json::to_string(&meta("p7", "ab")).unwrap();
        let keys = [
            "\"v\"",
            "\"uid\"",
            "\"id\"",
            "\"createdAt\"",
            "\"startedAt\"",
            "\"title\"",
            "\"titleSet\"",
            "\"shell\"",
            "\"args\"",
            "\"cwd\"",
            "\"cwdNow\"",
            "\"cols\"",
            "\"rows\"",
            "\"profile\"",
            "\"mirrorWindowId\"",
            "\"exited\"",
            "\"exitCode\"",
            "\"signal\"",
            "\"endedAt\"",
            "\"endReason\"",
            "\"seq\"",
            "\"lastOutputAt\"",
            "\"checkpointAt\"",
            "\"holder\"",
            "\"proxyOf\"",
            "\"claude\"",
            "\"restoreCount\"",
            "\"logs\"",
            "\"cleanEnd\"",
        ];
        let mut at = 0;
        for k in keys {
            let found = text[at..].find(k).map(|i| i + at);
            assert!(found.is_some(), "{k} missing or out of order in {text}");
            at = found.unwrap_or(at);
        }
        let back: SessionMeta = serde_json::from_str(&text).unwrap();
        assert_eq!(back, meta("p7", "ab"));
        // A meta.json from an older writer (missing keys) still loads.
        let old: SessionMeta = serde_json::from_str(r#"{"v":1,"uid":"x","id":"p1"}"#).unwrap();
        assert_eq!(old.id, "p1");
    }

    #[test]
    fn next_id_max_rule() {
        let dir =
            std::env::temp_dir().join(format!("ptyd-reg-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(dir.join("ptyd")).unwrap();
        std::fs::write(dir.join("ptyd").join("state.json"), r#"{"v":1,"nextId":9}"#).unwrap();
        let reg = Registry::new(5, dir.clone());
        assert_eq!(reg.next_value(), 5);
        reg.load_state();
        assert_eq!(reg.next_value(), 9);
        reg.insert_loaded(meta("p12", "u12"));
        assert_eq!(reg.next_value(), 13);
        assert_eq!(reg.next_id(20), 20);
        assert_eq!(reg.next_id(3), 20);
        let saved = std::fs::read_to_string(dir.join("ptyd").join("state.json")).unwrap();
        assert_eq!(saved, r#"{"v":1,"nextId":20}"#);
        // A second copy of the same id or uid is ignored.
        reg.insert_loaded(meta("p12", "other"));
        reg.insert_loaded(meta("p40", "u12"));
        assert_eq!(reg.all().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn id_collision_gives_a_new_local_id() {
        let reg = Registry::new(1, std::env::temp_dir());
        let mut m = meta("p3", "u3");
        m.created_at = 100;
        m.exited = true;
        reg.insert_loaded(m);
        let mut g = lock(&reg.inner);
        // Free id: kept.
        assert_eq!(g.claim_id("p8", 5), "p8");
        assert_eq!(g.next, 9);
        // Taken by a different session (another createdAt): fresh id.
        assert_eq!(g.claim_id("p3", 200), "p9");
        // Taken by a stored copy of the same session (same createdAt, not running): replaced.
        assert_eq!(g.claim_id("p3", 100), "p3");
        assert_eq!(g.sessions.len(), 0);
        // Not a pN id: fresh id.
        assert_eq!(g.claim_id("weird", 1), "p10");
    }
}
