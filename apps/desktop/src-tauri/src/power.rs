//! Flushes at shutdown, log-off, sleep and Quit (2.4 handoff, C4.5), and the host's texts about
//! them: the Quit warning and the tray's safe line.
//!
//! The budget logic is here, apart from the OS hooks, so `cargo test` covers it. The hooks take a
//! flush callback (main.rs passes `Services::flush_all_kind`) and never wait past its budget:
//! - Windows: a hidden top-level window on thread `tp-power` with its own message loop.
//!   `WM_QUERYENDSESSION` (shut down, restart, log-off; not `ENDSESSION_CLOSEAPP`, which the
//!   updater and Restart Manager send) holds the shutdown with a reason and starts a 5 s flush.
//!   `WM_ENDSESSION` waits for it (≤ 5 s from the query), then the host stops. `PBT_APMSUSPEND`
//!   flushes ≤ 2 s.
//! - macOS: NSWorkspace will-sleep and will-power-off observers flush ≤ 5 s on the main thread
//!   (Apple: a will-sleep observer may delay sleep for up to 30 s).
//!
//! Continuous upload is the real protection; these flushes are best effort.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tp_services::FlushKind;

/// The hooks' flush: (time left, why) → (done, left).
pub type FlushFn = Arc<dyn Fn(Duration, FlushKind) -> (u32, u32) + Send + Sync>;
/// Run when Windows ends the session, after its flush: the host stops, as at exit.
pub type EndFn = Arc<dyn Fn() + Send + Sync>;

/// What the OS hooks call.
pub struct Hooks {
    pub flush: FlushFn,
    pub end: EndFn,
}

/// The Quit warning's buttons (C14).
pub const QUIT_ANYWAY: &str = "Quit anyway";
pub const WAIT: &str = "Wait";

/// The method the tray asks every 30 s (C2).
const GET: &str = "sync.handoff.get";
/// An end-session flush that started this recently already did the exit flush's work.
const END_RECENT: Duration = Duration::from_secs(60);
/// The longest tray tooltip: Windows keeps 127 characters (UTF-16).
const TIP_MAX: usize = 127;
/// The upload speed limit when the answer names none (KiB/s, C4.1).
const KIBPS_DEFAULT: u64 = 150;

static INSTALLED: AtomicBool = AtomicBool::new(false);
/// When the last end-session flush started.
static END_SESSION_AT: Mutex<Option<Instant>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How long a flush of `kind` may take (§5): Quit 8 s, Exit 3 s, Windows end session 5 s,
/// Windows suspend 2 s, macOS sleep 5 s (macOS power off is an end session: 5 s).
pub fn budget(kind: FlushKind) -> Duration {
    let secs = match kind {
        FlushKind::Quit => 8,
        FlushKind::Exit => 3,
        FlushKind::EndSession => 5,
        FlushKind::Suspend => 2,
        FlushKind::Sleep => 5,
    };
    Duration::from_secs(secs)
}

/// A flush running on its own thread.
pub struct Started {
    rx: mpsc::Receiver<(u32, u32)>,
    deadline: Instant,
}

impl Started {
    /// Its result, waiting at most until the end of its budget. None when it did not finish in
    /// time (it goes on by itself).
    pub fn wait(self) -> Option<(u32, u32)> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        self.rx.recv_timeout(left).ok()
    }
}

/// Starts `f` on thread `tp-flush` with the time left of `budget`, counted from now. None when
/// the thread cannot start.
pub fn start_flush<F>(f: F, budget: Duration) -> Option<Started>
where
    F: FnOnce(Duration) -> (u32, u32) + Send + 'static,
{
    let deadline = Instant::now() + budget;
    let (tx, rx) = mpsc::channel();
    let work = move || {
        let left = deadline.saturating_duration_since(Instant::now());
        let _ = tx.send(f(left));
    };
    let builder = thread::Builder::new().name("tp-flush".into());
    let spawned = builder.spawn(work);
    spawned.ok().map(|_| Started { rx, deadline })
}

/// Runs `f` within `budget` and waits for it at most that long (C4.5): (done, left), or None
/// when it did not finish in time.
pub fn flush_with_budget<F>(f: F, budget: Duration) -> Option<(u32, u32)>
where
    F: FnOnce(Duration) -> (u32, u32) + Send + 'static,
{
    start_flush(f, budget)?.wait()
}

/// Notes that an end-session flush starts (Windows end session, macOS power off).
pub fn note_end_session() {
    *lock(&END_SESSION_AT) = Some(Instant::now());
}

/// How long ago the last end-session flush started.
pub fn end_session_age() -> Option<Duration> {
    let started = *lock(&END_SESSION_AT);
    started.map(|at| at.elapsed())
}

/// Whether `RunEvent::Exit` flushes (3 s): not after Quit (`exiting` was set: Quit flushed 8 s),
/// nor right after an end-session flush (`end_age`: how long ago it started).
pub fn exit_flush_wanted(exiting: bool, end_age: Option<Duration>) -> bool {
    !exiting && end_age.is_none_or(|age| age > END_RECENT)
}

/// The Quit warning while `pending` projects are not all on the server (C14); None when they are.
pub fn quit_warning(pending: u32) -> Option<String> {
    match pending {
        0 => None,
        1 => Some("Not everything is on your server yet (1 project).".to_string()),
        n => Some(format!("Not everything is on your server yet ({n} projects).")),
    }
}

/// The safe line (C14) from a `sync.handoff.get` answer at `now_ms`: "Everything is on your
/// server · last upload 12 s ago", or "Still copying to your server: 3 of 14 projects, about
/// 20 min. Keep this PC on until it says done."; None while handoff is off.
pub fn safe_line(answer: &Value, now_ms: u64) -> Option<String> {
    let flag = |k: &str| answer.get(k).and_then(Value::as_bool) == Some(true);
    if !flag("configured") || !flag("on") {
        return None;
    }
    let publish = answer.get("publish").filter(|p| p.is_object())?;
    let num = |k: &str| publish.get(k).and_then(Value::as_u64).unwrap_or(0);
    // `pending` counts the unseeded checkouts too (`Services::handoff_pending`).
    let left = num("pending").max(num("unseeded"));
    if left > 0 {
        let total = num("checkouts").max(left);
        let done = total - left;
        let kibps = answer.pointer("/speed/kibps").and_then(Value::as_u64);
        let eta = eta_text(num("bytesLeft"), kibps.unwrap_or(KIBPS_DEFAULT));
        let noun = if total == 1 { "project" } else { "projects" };
        let text = format!(
            "Still copying to your server: {done} of {total} {noun}{eta}. Keep this PC on until \
             it says done."
        );
        return Some(text);
    }
    let last = publish.get("lastUp").and_then(Value::as_u64);
    let Some(at) = last.filter(|at| *at > 0) else {
        return Some("Everything is on your server".to_string());
    };
    let ago = ago_text(now_ms.saturating_sub(at));
    Some(format!("Everything is on your server · last upload {ago}"))
}

/// ", about 20 min" for `bytes` at `kibps` KiB/s; "" when nothing is known.
fn eta_text(bytes: u64, kibps: u64) -> String {
    let rate = kibps.saturating_mul(1024);
    if bytes == 0 || rate == 0 {
        return String::new();
    }
    let mins = bytes.div_ceil(rate).div_ceil(60).max(1);
    if mins < 120 {
        return format!(", about {mins} min");
    }
    format!(", about {} h", mins.div_ceil(60))
}

/// "12 s ago", "3 min ago", "2 h ago", "1 day ago", "4 days ago".
fn ago_text(ms: u64) -> String {
    let secs = ms / 1000;
    match secs {
        0..=59 => format!("{secs} s ago"),
        60..=3_599 => format!("{} min ago", secs / 60),
        3_600..=86_399 => format!("{} h ago", secs / 3_600),
        86_400..=172_799 => "1 day ago".to_string(),
        _ => format!("{} days ago", secs / 86_400),
    }
}

/// The tray tooltip: "TermPocket: <status>", with the safe line on a second line while handoff
/// is on. When both do not fit, "TermPocket: <safe line>" (cut to fit).
pub fn tooltip(status: &str, safe: Option<&str>) -> String {
    let plain = format!("TermPocket: {status}");
    let Some(safe) = safe else {
        return plain;
    };
    let both = format!("{plain}\n{safe}");
    if utf16_len(&both) <= TIP_MAX {
        return both;
    }
    cut(&format!("TermPocket: {safe}"), TIP_MAX)
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `text` cut to `max` UTF-16 units, ending in "…" when it was cut.
fn cut(text: &str, max: usize) -> String {
    if utf16_len(text) <= max {
        return text.to_string();
    }
    let mut out = String::new();
    // The "…".
    let mut used = 1;
    for c in text.chars() {
        used += c.len_utf16();
        if used > max {
            break;
        }
        out.push(c);
    }
    out.push('…');
    out
}

/// The services line of call `id`: `sync.handoff.get` from a local caller (the tray, over its
/// own in-process link).
pub fn get_call(id: u64) -> String {
    let client = json!({"id": "tray", "local": true, "deviceId": "local"});
    let call = json!({"op": "call", "id": id, "m": GET, "p": {}, "client": client});
    call.to_string()
}

/// The answer to call `id` in a services line (`{"t":"res","id","ok":true,"r"}`, or its error
/// `code`); None for any other line (events, other calls).
pub fn res_of(line: &str, id: u64) -> Option<Result<Value, String>> {
    if !line.contains("\"res\"") {
        return None;
    }
    let frame: Value = serde_json::from_str(line.trim()).ok()?;
    let t = frame.get("t").and_then(Value::as_str);
    if t != Some("res") || frame.get("id").and_then(Value::as_u64) != Some(id) {
        return None;
    }
    if frame.get("ok").and_then(Value::as_bool) == Some(true) {
        return Some(Ok(frame.get("r").cloned().unwrap_or(Value::Null)));
    }
    let code = frame.get("code").and_then(Value::as_str);
    Some(Err(code.unwrap_or("E_FAILED").to_string()))
}

/// Starts the OS hooks, once (a second call does nothing). Windows: thread `tp-power`. macOS:
/// call it on the main thread (Tauri's `setup`). Other systems: nothing.
pub fn install(hooks: Hooks) {
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    os::install(hooks);
}

/// One OS hook's flush of `kind`, on its own thread, waited for within the kind's budget.
#[cfg(any(windows, target_os = "macos"))]
fn run_hook(flush: &FlushFn, kind: FlushKind) {
    if kind == FlushKind::EndSession {
        note_end_session();
    }
    let flush = Arc::clone(flush);
    let _ = flush_with_budget(move |left| flush(left, kind), budget(kind));
}

#[cfg(windows)]
mod os {
    use std::sync::{Arc, Mutex, OnceLock};

    use tp_services::FlushKind;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
    use windows::Win32::System::Threading::SetProcessShutdownParameters;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW,
        TranslateMessage, ENDSESSION_CLOSEAPP, MSG, WM_ENDSESSION, WM_QUERYENDSESSION, WNDCLASSW,
        WS_EX_TOOLWINDOW, WS_POPUP,
    };

    use super::{budget, lock, note_end_session, run_hook, start_flush, Hooks, Started};

    /// `WM_POWERBROADCAST` and its `PBT_APMSUSPEND` event (winuser.h).
    const WM_POWERBROADCAST: u32 = 0x0218;
    const PBT_APMSUSPEND: usize = 0x0004;
    /// Ahead of the default level (0x280) in the shutdown order, so the flush starts earlier.
    const SHUTDOWN_LEVEL: u32 = 0x380;
    /// What Windows shows while TermPocket holds the shutdown.
    const REASON: &str = "TermPocket is saving your work to your server";

    struct State {
        hooks: Hooks,
        /// The end-session flush that `WM_QUERYENDSESSION` started.
        flushing: Mutex<Option<Started>>,
    }

    static STATE: OnceLock<State> = OnceLock::new();

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(super) fn install(hooks: Hooks) {
        let state = State {
            hooks,
            flushing: Mutex::new(None),
        };
        if STATE.set(state).is_err() {
            return;
        }
        // Best effort: without the window nothing flushes at shutdown; the upload that runs all
        // the time still does its work.
        let _ = std::thread::Builder::new()
            .name("tp-power".into())
            .spawn(run);
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        let close_app = (lp.0 as usize as u32) & ENDSESSION_CLOSEAPP != 0;
        match msg {
            WM_QUERYENDSESSION => {
                if !close_app {
                    query(hwnd);
                }
                LRESULT(1)
            }
            WM_ENDSESSION => {
                if wp.0 == 0 {
                    cancelled(hwnd);
                } else if !close_app {
                    ending(hwnd);
                }
                LRESULT(0)
            }
            WM_POWERBROADCAST => {
                if wp.0 == PBT_APMSUSPEND {
                    suspend();
                }
                LRESULT(1)
            }
            // SAFETY: the default handling of every other message, with the arguments we got.
            _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        }
    }

    /// Shut down, restart or log-off was asked: hold it with the reason and start the 5 s flush.
    fn query(hwnd: HWND) {
        let Some(state) = STATE.get() else {
            return;
        };
        let reason = wide(REASON);
        // SAFETY: `hwnd` is this thread's window; `reason` outlives the call.
        let _ = unsafe { ShutdownBlockReasonCreate(hwnd, PCWSTR(reason.as_ptr())) };
        note_end_session();
        let flush = Arc::clone(&state.hooks.flush);
        let kind = FlushKind::EndSession;
        let started = start_flush(move |left| flush(left, kind), budget(kind));
        *lock(&state.flushing) = started;
    }

    /// The session ends: wait for the flush (≤ 5 s from the query), let Windows go on, stop.
    fn ending(hwnd: HWND) {
        let Some(state) = STATE.get() else {
            return;
        };
        let flushing = lock(&state.flushing).take();
        if let Some(started) = flushing {
            let _ = started.wait();
        }
        // SAFETY: `hwnd` is this thread's window.
        let _ = unsafe { ShutdownBlockReasonDestroy(hwnd) };
        (state.hooks.end)();
    }

    /// Another program cancelled the shutdown: the flush finishes by itself.
    fn cancelled(hwnd: HWND) {
        if let Some(state) = STATE.get() {
            *lock(&state.flushing) = None;
        }
        // SAFETY: `hwnd` is this thread's window.
        let _ = unsafe { ShutdownBlockReasonDestroy(hwnd) };
    }

    /// Windows suspends (sleep, hibernate): flush ≤ 2 s and wait.
    fn suspend() {
        if let Some(state) = STATE.get() {
            run_hook(&state.hooks.flush, FlushKind::Suspend);
        }
    }

    /// A hidden top-level window (never shown; a message-only window gets no broadcasts) and a
    /// message loop on this thread, as termpocket-ptyd's end-session window (boot.rs).
    fn run() {
        // SAFETY: a plain Win32 call; failing keeps the default shutdown order.
        let _ = unsafe { SetProcessShutdownParameters(SHUTDOWN_LEVEL, 0) };
        let class = wide("TermPocketPower");
        // SAFETY: plain Win32 calls on this thread; the strings outlive the window class and the
        // window, which live as long as the process.
        unsafe {
            let Ok(module) = GetModuleHandleW(PCWSTR::null()) else {
                return;
            };
            let hinst = HINSTANCE(module.0);
            let mut wc: WNDCLASSW = std::mem::zeroed();
            wc.lpfnWndProc = Some(wndproc);
            wc.hInstance = hinst;
            wc.lpszClassName = PCWSTR(class.as_ptr());
            if RegisterClassW(&wc) == 0 {
                return;
            }
            let window = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                PCWSTR(class.as_ptr()),
                PCWSTR(class.as_ptr()),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinst),
                None,
            );
            if window.is_err() {
                return;
            }
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod os {
    use std::ptr::NonNull;
    use std::sync::Arc;

    use block2::RcBlock;
    use objc2_app_kit::{
        NSWorkspace, NSWorkspaceWillPowerOffNotification, NSWorkspaceWillSleepNotification,
    };
    use objc2_foundation::NSNotification;
    use tp_services::FlushKind;

    use super::{run_hook, FlushFn, Hooks};

    type Observer = RcBlock<dyn Fn(NonNull<NSNotification>)>;

    /// The observer block: the flush of `kind`, waited for (≤ its budget) on the posting thread.
    fn observer(flush: FlushFn, kind: FlushKind) -> Observer {
        RcBlock::new(move |_note: NonNull<NSNotification>| {
            run_hook(&flush, kind);
        })
    }

    pub(super) fn install(hooks: Hooks) {
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        // SAFETY: AppKit's notification names, immutable statics. Power off (log out, restart,
        // shut down) ends the process: it flushes as an end of session. Sleep keeps it running.
        let names = unsafe {
            [
                (NSWorkspaceWillSleepNotification, FlushKind::Sleep),
                (NSWorkspaceWillPowerOffNotification, FlushKind::EndSession),
            ]
        };
        for (name, kind) in names {
            let block = observer(Arc::clone(&hooks.flush), kind);
            // SAFETY: the block captures Send + Sync values only and the center keeps its own
            // copy; with no queue it runs on the thread that posts (the main thread). The center
            // holds the observer until the process ends.
            let _ = unsafe {
                center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block)
            };
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod os {
    /// No power hooks on this system.
    pub(super) fn install(_hooks: super::Hooks) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000_000;

    fn answer(publish: Value) -> Value {
        json!({"configured": true, "on": true, "speed": {"kibps": 150, "busyMs": 0},
            "publish": publish})
    }

    #[test]
    fn budgets_follow_the_kind() {
        let secs = |kind| budget(kind).as_secs();
        assert_eq!(secs(FlushKind::Quit), 8);
        assert_eq!(secs(FlushKind::Exit), 3);
        assert_eq!(secs(FlushKind::EndSession), 5);
        assert_eq!(secs(FlushKind::Suspend), 2);
        assert_eq!(secs(FlushKind::Sleep), 5);
    }

    #[test]
    fn a_flush_gets_the_time_left_and_its_result_comes_back() {
        let limit = Duration::from_secs(5);
        let got = flush_with_budget(move |left| (u32::from(left <= limit), 7), limit);
        assert_eq!(got, Some((1, 7)));
    }

    #[test]
    fn a_slow_flush_is_not_waited_for_past_its_budget() {
        let started = Instant::now();
        let slow = |_left: Duration| {
            thread::sleep(Duration::from_millis(1500));
            (1, 0)
        };
        let got = flush_with_budget(slow, Duration::from_millis(100));
        assert!(got.is_none());
        assert!(started.elapsed() < Duration::from_millis(1200));
    }

    #[test]
    fn a_result_that_came_in_time_is_kept_after_the_deadline() {
        let started = start_flush(|_| (3, 1), Duration::from_millis(50)).unwrap();
        thread::sleep(Duration::from_millis(500));
        assert_eq!(started.wait(), Some((3, 1)));
    }

    #[test]
    fn the_exit_flush_runs_only_when_nothing_flushed_before() {
        assert!(exit_flush_wanted(false, None));
        assert!(!exit_flush_wanted(true, None));
        let recent = Some(Duration::from_secs(5));
        assert!(!exit_flush_wanted(false, recent));
        let old = Some(Duration::from_secs(600));
        assert!(exit_flush_wanted(false, old));
        assert!(!exit_flush_wanted(true, old));
        note_end_session();
        let age = end_session_age();
        assert!(age.is_some_and(|a| a < END_RECENT));
        assert!(!exit_flush_wanted(false, age));
    }

    #[test]
    fn the_quit_warning_counts_projects() {
        assert_eq!(quit_warning(0), None);
        let one = "Not everything is on your server yet (1 project).";
        assert_eq!(quit_warning(1).as_deref(), Some(one));
        let three = "Not everything is on your server yet (3 projects).";
        assert_eq!(quit_warning(3).as_deref(), Some(three));
        assert_eq!((QUIT_ANYWAY, WAIT), ("Quit anyway", "Wait"));
    }

    #[test]
    fn the_safe_line_says_when_everything_is_on_the_server() {
        let up = NOW - 12_000;
        let done = json!({"checkouts": 14, "unseeded": 0, "pending": 0, "lastUp": up});
        let want = "Everything is on your server · last upload 12 s ago";
        assert_eq!(safe_line(&answer(done), NOW).as_deref(), Some(want));
        let never = json!({"checkouts": 0, "pending": 0, "lastUp": null});
        let want = "Everything is on your server";
        assert_eq!(safe_line(&answer(never), NOW).as_deref(), Some(want));
        assert_eq!(ago_text(59_999), "59 s ago");
        assert_eq!(ago_text(3 * 60_000), "3 min ago");
        assert_eq!(ago_text(2 * 3_600_000 + 5), "2 h ago");
        assert_eq!(ago_text(86_400_000), "1 day ago");
        assert_eq!(ago_text(4 * 86_400_000), "4 days ago");
    }

    #[test]
    fn the_safe_line_says_what_is_still_copying() {
        // 11 of 14 projects left: 184 320 000 bytes at 150 KiB/s take 20 minutes.
        let bytes: u64 = 1200 * 150 * 1024;
        let seeding = json!({"checkouts": 14, "unseeded": 11, "pending": 11, "bytesLeft": bytes,
            "seeding": {"name": "app", "done": 3, "total": 14}, "lastUp": null});
        let want = "Still copying to your server: 3 of 14 projects, about 20 min. \
                    Keep this PC on until it says done.";
        assert_eq!(safe_line(&answer(seeding), NOW).as_deref(), Some(want));
        // Seeded, with changes not uploaded yet, of an unknown size.
        let pending = json!({"checkouts": 1, "unseeded": 0, "pending": 1, "bytesLeft": 0});
        let want = "Still copying to your server: 0 of 1 project. \
                    Keep this PC on until it says done.";
        assert_eq!(safe_line(&answer(pending), NOW).as_deref(), Some(want));
        assert_eq!(eta_text(0, 150), "");
        assert_eq!(eta_text(5, 0), "");
        assert_eq!(eta_text(1, 150), ", about 1 min");
        assert_eq!(eta_text(bytes, 150), ", about 20 min");
        assert_eq!(eta_text(3 * 3600 * 1024, 1), ", about 3 h");
    }

    #[test]
    fn no_safe_line_while_handoff_is_off() {
        let publish = json!({"checkouts": 3, "pending": 1});
        let mut off = answer(publish.clone());
        off["on"] = json!(false);
        assert_eq!(safe_line(&off, NOW), None);
        let mut fresh = answer(publish);
        fresh["configured"] = json!(false);
        assert_eq!(safe_line(&fresh, NOW), None);
        let bare = json!({"configured": true, "on": true});
        assert_eq!(safe_line(&bare, NOW), None);
        assert_eq!(safe_line(&Value::Null, NOW), None);
    }

    #[test]
    fn the_tooltip_adds_the_safe_line_and_fits_windows() {
        let status = "Phone access: relay ✓";
        let plain = tooltip(status, None);
        assert_eq!(plain, "TermPocket: Phone access: relay ✓");
        let safe = "Everything is on your server · last upload 12 s ago";
        let both = tooltip(status, Some(safe));
        assert_eq!(both, format!("TermPocket: {status}\n{safe}"));
        let long = "Still copying to your server: 3 of 14 projects, about 20 min. \
                    Keep this PC on until it says done.";
        let tip = tooltip(status, Some(long));
        assert_eq!(tip, format!("TermPocket: {long}"));
        let huge = "x".repeat(200);
        let clipped = tooltip(status, Some(&huge));
        assert_eq!(clipped.encode_utf16().count(), TIP_MAX);
        assert!(clipped.starts_with("TermPocket: xxx"));
        assert!(clipped.ends_with('…'));
    }

    #[test]
    fn answers_are_read_from_the_services_lines() {
        let call: Value = serde_json::from_str(&get_call(7)).unwrap();
        assert_eq!(call["op"], "call");
        assert_eq!(call["m"], "sync.handoff.get");
        assert_eq!(call["id"], 7);
        assert_eq!(call["client"]["local"], true);
        let ok = r#"{"t":"res","id":7,"ok":true,"r":{"on":true}}"#;
        assert_eq!(res_of(ok, 7), Some(Ok(json!({"on": true}))));
        assert_eq!(res_of(ok, 8), None);
        let failed = r#"{"t":"res","id":7,"ok":false,"e":"unknown method","code":"E_NOMETHOD"}"#;
        assert_eq!(res_of(failed, 7), Some(Err("E_NOMETHOD".to_string())));
        let event = r#"{"t":"evt","ev":"pty.changed","p":{"sessions":[]}}"#;
        assert_eq!(res_of(event, 7), None);
        assert_eq!(res_of("not json \"res\"", 7), None);
    }
}
