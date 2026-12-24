//! The VS Code hub (m67 §6.11; vscodeHub.js, PROTOCOL §5): the extension windows on `/vscode`,
//! `vsc.*` for phones, the windows' events, and the door's side of mirrored terminals (§5.3).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::conn::{ConnHandle, RequestFuture, RpcError};
use crate::door::{Caller, DoorError, Reply};
use crate::lines::intern_code;
use crate::log::Log;
use crate::ptyfacade::{BroadcastFn, MirrorSink, OpenFuture, PtyFacade};
use crate::util::{js_slice, lock, now_ms};

const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const MIRROR_OPEN_TIMEOUT: Duration = Duration::from_secs(30);
/// Most mirror terminals one window may re-bind in one request.
const MAX_REBIND: usize = 200;
/// Extension events that are plumbing, not forwarded to phones as `vsc.event`.
const INTERNAL_EVENTS: [&str; 4] = [
    "window.update",
    "mirror.input",
    "mirror.resize",
    "mirror.closed",
];
/// Clipboard formats a text-only restore brings back faithfully (vscodeHub.js:19).
const RESTORABLE_CLIP_FORMATS: &str = concat!(
    r"^(UnicodeText|Text|OEMText|Locale|System\.String|CanIncludeInClipboardHistory|",
    r"CanUploadToCloudClipboard|ExcludeClipboardContentFromMonitorProcessing|",
    r"Chromium internal source .*)$"
);

/// The `vsc.*` methods answered here.
pub(crate) const METHODS: [&str; 2] = ["vsc.windows", "vsc.call"];

/// `VscodeHandler::hello`: `{version}`, or why the hello is refused (`bad hello`).
type HelloResult = Result<Value, String>;

/// `door.clipFormats` of the helper part: `{formats, restorable?}`.
pub(crate) type ClipFn = Arc<dyn Fn() -> OpenFuture + Send + Sync>;

/// An extension window's connection as the hub uses it (rpc.js `makeConn`).
pub(crate) trait ExtConn: Send + Sync {
    fn is_open(&self) -> bool;
    /// Queues a request now; the future is its answer: the window's error (a wire `code` and
    /// its `data` kept), `ETIMEDOUT` after `timeout`, `ECONNCLOSED` when the socket closes
    /// first.
    fn request(&self, m: &str, p: Value, timeout: Duration) -> RequestFuture;
    fn notify(&self, ev: &str, p: Value);
    fn close(&self, code: u16, reason: &str);
}

/// `typeof v === 'string' ? v.slice(0, max) : ''`.
fn text(v: Option<&Value>, max: usize) -> String {
    v.and_then(Value::as_str)
        .map(|s| js_slice(s, max).to_string())
        .unwrap_or_default()
}

/// At most 100 strings of an array.
fn strings(v: Option<&Value>) -> Vec<String> {
    let Some(items) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|x| x.as_str().map(String::from))
        .take(100)
        .collect()
}

fn plain(message: impl Into<String>) -> DoorError {
    DoorError {
        code: None,
        message: message.into(),
        data: None,
    }
}

#[derive(Clone)]
struct Info {
    window_id: String,
    name: String,
    folders: Vec<String>,
    vscode_version: String,
    focused: bool,
    connected_at: u64,
}

impl Info {
    fn to_json(&self) -> Value {
        json!({
            "windowId": self.window_id, "name": self.name, "folders": self.folders,
            "vscodeVersion": self.vscode_version, "focused": self.focused,
            "connectedAt": self.connected_at,
        })
    }
}

struct Window {
    seq: u64,
    info: Info,
    conn: Arc<dyn ExtConn>,
}

/// The hub (`FrontDoorDeps.vscode` through [`HubHandler`]).
pub(crate) struct Hub {
    me: Weak<Hub>,
    log: Log,
    pty: Arc<PtyFacade>,
    version: String,
    call_timeout: Duration,
    restorable: Option<Regex>,
    next: AtomicU64,
    /// In connection order.
    windows: Mutex<Vec<Window>>,
    clip: Mutex<Option<ClipFn>>,
    broadcast: Mutex<Option<BroadcastFn>>,
}

impl Hub {
    pub(crate) fn new(
        log: Log,
        pty: Arc<PtyFacade>,
        version: &str,
        call_timeout: Option<Duration>,
    ) -> Arc<Hub> {
        let hub = Arc::new_cyclic(|me| Hub {
            me: me.clone(),
            log,
            pty: Arc::clone(&pty),
            version: version.to_string(),
            call_timeout: call_timeout.unwrap_or(CALL_TIMEOUT),
            restorable: Regex::new(RESTORABLE_CLIP_FORMATS).ok(),
            next: AtomicU64::new(0),
            windows: Mutex::new(Vec::new()),
            clip: Mutex::new(None),
            broadcast: Mutex::new(None),
        });
        let sink: Arc<dyn MirrorSink> = Arc::new(HubSink(Arc::downgrade(&hub)));
        pty.set_mirror_sink(Some(sink));
        let weak = Arc::downgrade(&hub);
        pty.set_window_name(Some(Arc::new(move |w: &str| {
            weak.upgrade()
                .and_then(|h| h.name_of(w))
                .unwrap_or_default()
        })));
        hub
    }

    /// `vsc.windows`, `vsc.event` to every `/ws` client.
    pub(crate) fn set_broadcast(&self, f: Option<BroadcastFn>) {
        *lock(&self.broadcast) = f;
    }

    /// The helper part's clipboard formats (`clipboard.info`).
    pub(crate) fn set_clipboard(&self, f: Option<ClipFn>) {
        *lock(&self.clip) = f;
    }

    fn emit(&self, ev: &str, p: Value) {
        let f = lock(&self.broadcast).clone();
        if let Some(f) = f {
            f(ev, p);
        }
    }

    /// The connected windows (`vsc.windows`).
    pub(crate) fn window_list(&self) -> Vec<Value> {
        lock(&self.windows)
            .iter()
            .map(|w| w.info.to_json())
            .collect()
    }

    fn broadcast_windows(&self) {
        self.emit("vsc.windows", json!({ "windows": self.window_list() }));
    }

    fn name_of(&self, window: &str) -> Option<String> {
        let windows = lock(&self.windows);
        windows
            .iter()
            .find(|w| w.info.window_id == window)
            .map(|w| w.info.name.clone())
    }

    /// The connection of an open window.
    fn conn_of(&self, window: Option<&str>) -> Result<Arc<dyn ExtConn>, DoorError> {
        let conn = window.and_then(|id| {
            let windows = lock(&self.windows);
            windows
                .iter()
                .find(|w| w.info.window_id == id)
                .map(|w| Arc::clone(&w.conn))
        });
        match conn {
            Some(c) if c.is_open() => Ok(c),
            _ => Err(plain("vscode window not connected")),
        }
    }

    /// A `hello` that passed the token check: the window is registered (replacing an older
    /// connection of the same window). Returns `{version}` and the entry's sequence number (for
    /// [`Hub::on_close`]).
    pub(crate) fn hello(&self, conn: Arc<dyn ExtConn>, p: &Value) -> Result<(Value, u64), String> {
        let window_id = text(p.get("windowId"), 200);
        if window_id.is_empty() {
            return Err("hello: windowId required".to_string());
        }
        let existing = {
            let mut windows = lock(&self.windows);
            let at = windows.iter().position(|w| w.info.window_id == window_id);
            at.map(|i| windows.remove(i))
        };
        if let Some(old) = existing {
            self.log.info(&format!(
                "vscode window {window_id} reconnected; replacing old connection"
            ));
            self.pty.clear_mirrors_for_window(&window_id);
            old.conn.close(4409, "replaced by a new connection");
        }
        let name = text(p.get("name"), 200);
        let info = Info {
            window_id: window_id.clone(),
            name: if name.is_empty() {
                "VS Code".to_string()
            } else {
                name
            },
            folders: strings(p.get("folders")),
            vscode_version: text(p.get("vscodeVersion"), 50),
            focused: p.get("focused").and_then(Value::as_bool).unwrap_or(false),
            connected_at: now_ms(),
        };
        let pid = p.get("pid").and_then(Value::as_i64);
        let seq = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        let shown = info.name.clone();
        lock(&self.windows).push(Window { seq, info, conn });
        let tail = pid.map(|p| format!(", pid {p}")).unwrap_or_default();
        self.log.info(&format!(
            "vscode window \"{shown}\" ({window_id}) connected{tail}"
        ));
        let me = self.me.clone();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                tokio::task::yield_now().await;
                if let Some(me) = me.upgrade() {
                    me.broadcast_windows();
                }
            });
        }
        Ok((json!({ "version": self.version }), seq))
    }

    /// The window's socket closed.
    pub(crate) fn on_close(&self, window: &str, seq: u64) {
        let gone = {
            let mut windows = lock(&self.windows);
            let at = windows
                .iter()
                .position(|w| w.info.window_id == window && w.seq == seq);
            at.map(|i| windows.remove(i))
        };
        let Some(gone) = gone else {
            return;
        };
        self.pty.clear_mirrors_for_window(window);
        let name = &gone.info.name;
        self.log
            .info(&format!("vscode window \"{name}\" ({window}) disconnected"));
        self.broadcast_windows();
    }

    /// An event from an extension window.
    pub(crate) fn on_event(&self, window: &str, ev: &str, p: Value) {
        let params = if p.is_object() { p.clone() } else { json!({}) };
        let id = params
            .get("ptyId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match ev {
            "window.update" => {
                {
                    let mut windows = lock(&self.windows);
                    let Some(w) = windows.iter_mut().find(|w| w.info.window_id == window) else {
                        return;
                    };
                    if params.get("name").is_some_and(Value::is_string) {
                        w.info.name = text(params.get("name"), 200);
                    }
                    if params.get("folders").is_some_and(Value::is_array) {
                        w.info.folders = strings(params.get("folders"));
                    }
                    if let Some(f) = params.get("focused").and_then(Value::as_bool) {
                        w.info.focused = f;
                    }
                }
                self.broadcast_windows();
            }
            "mirror.input" => {
                let Some(s) = self.pty.owned(window, id) else {
                    return;
                };
                if s.get("exited") == Some(&Value::Bool(true)) {
                    return;
                }
                if let Some(d) = params.get("d").filter(|d| d.is_string()) {
                    if let Err(e) = self.pty.input(id, Some(d)) {
                        let msg = e.message;
                        self.log
                            .debug(&format!("vscode {window}: mirror.input failed: {msg}"));
                    }
                }
            }
            "mirror.resize" => {
                if self.pty.owned(window, id).is_some() {
                    let (cols, rows) = (params.get("cols"), params.get("rows"));
                    if let Err(e) = self.pty.resize(id, cols, rows) {
                        let msg = e.message;
                        self.log
                            .debug(&format!("vscode {window}: mirror.resize failed: {msg}"));
                    }
                }
            }
            "mirror.closed" => {
                // The user closed the VS Code terminal: the terminal goes too (§5.3).
                if self.pty.owned(window, id).is_some() {
                    self.pty.clear_mirror(id);
                    if let Err(e) = self.pty.kill(id) {
                        let msg = e.message;
                        let line = format!("vscode {window}: mirror.closed kill failed: {msg}");
                        self.log.debug(&line);
                    }
                }
            }
            _ => {
                if INTERNAL_EVENTS.contains(&ev) {
                    return;
                }
                let known = lock(&self.windows)
                    .iter()
                    .any(|w| w.info.window_id == window);
                if known {
                    self.emit("vsc.event", json!({"windowId": window, "ev": ev, "p": p}));
                }
            }
        }
    }

    /// A request from an extension window.
    pub(crate) async fn on_request(&self, window: &str, m: &str, p: Value) -> Reply {
        let params = if p.is_object() { p } else { json!({}) };
        match m {
            "pty.create" => {
                let mut q = Map::new();
                for k in ["cwd", "title", "cols", "rows", "shell", "args"] {
                    if let Some(v) = params.get(k) {
                        q.insert(k.to_string(), v.clone());
                    }
                }
                q.insert("vscodeWindowId".to_string(), Value::from(window));
                let s = self.pty.create(Value::Object(q), None).await?;
                let s = self.pty.wait_for_pid(&s).await;
                // mirror.open goes out after this answer (the extension then knows the id).
                let id = s["id"].as_str().unwrap_or_default().to_string();
                let pty = Arc::clone(&self.pty);
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    rt.spawn(async move {
                        tokio::task::yield_now().await;
                        pty.open_mirror(&id, None);
                    });
                }
                Ok(s)
            }
            "mirror.rebind" => self.rebind(window, &params).await,
            "clipboard.info" => self.clipboard_info().await,
            _ => Err(plain(format!("unknown method: {m}"))),
        }
    }

    async fn rebind(&self, window: &str, params: &Value) -> Reply {
        let mut ids: Vec<String> = Vec::new();
        if let Some(items) = params.get("ptyIds").and_then(Value::as_array) {
            let given = items
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .take(MAX_REBIND);
            for id in given {
                if !ids.iter().any(|x| x == id) {
                    ids.push(id.to_string());
                }
            }
        }
        let mut out = Vec::new();
        for id in &ids {
            if self.conn_of(Some(window)).is_err() {
                break; // the window went away meanwhile
            }
            match self.pty.rebind_mirror(window, id).await {
                Ok(r) => out.push(r),
                Err(e) => {
                    let e = e.message;
                    out.push(json!({"ptyId": id, "ok": false, "gone": false, "e": e}));
                }
            }
        }
        if !ids.is_empty() {
            let ok = out.iter().filter(|r| r["ok"] == Value::Bool(true)).count();
            let n = ids.len();
            self.log.info(&format!(
                "vscode window {window}: re-bound {ok}/{n} mirrored terminal(s)"
            ));
        }
        Ok(json!({ "sessions": out }))
    }

    async fn clipboard_info(&self) -> Reply {
        let f = lock(&self.clip).clone();
        let Some(f) = f else {
            return Err(plain("clipboard not available"));
        };
        let r = f().await.map_err(plain)?;
        let formats: Vec<String> = r
            .get("formats")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .take(200)
                    .collect()
            })
            .unwrap_or_default();
        let all_text = formats
            .iter()
            .all(|f| self.restorable.as_ref().is_some_and(|re| re.is_match(f)));
        let restorable = all_text && r.get("restorable") != Some(&Value::Bool(false));
        Ok(json!({"formats": formats, "restorable": restorable}))
    }

    /// `vsc.windows`, `vsc.call`; `None` for other methods.
    pub(crate) async fn call(&self, m: &str, p: Value, _c: &Caller) -> Option<Reply> {
        match m {
            "vsc.windows" => Some(Ok(Value::Array(self.window_list()))),
            "vsc.call" => Some(self.vsc_call(p).await),
            _ => None,
        }
    }

    async fn vsc_call(&self, p: Value) -> Reply {
        let mut window = p.get("windowId").cloned().unwrap_or(Value::Null);
        if window.is_null() {
            let windows = lock(&self.windows);
            if windows.len() == 1 {
                window = Value::from(windows[0].info.window_id.as_str());
            }
        }
        let conn = self.conn_of(window.as_str())?;
        let Some(m) = p.get("m").and_then(Value::as_str).filter(|m| !m.is_empty()) else {
            return Err(plain("m (method name) required"));
        };
        let params = match p.get("p") {
            None => json!({}),
            Some(v) => v.clone(),
        };
        match conn.request(m, params, self.call_timeout).await {
            Ok(v) => Ok(v),
            Err(e) => Err(call_error(e)),
        }
    }

    /// `/status.vscode`.
    pub(crate) fn monitor_status(&self) -> Value {
        let windows = lock(&self.windows);
        let list: Vec<Value> = windows
            .iter()
            .map(|w| {
                json!({"windowId": w.info.window_id, "name": w.info.name,
                    "folders": w.info.folders, "connectedAt": w.info.connected_at})
            })
            .collect();
        Value::Array(list)
    }

    /// Door stop: every window is told and dropped.
    pub(crate) fn dispose(&self) {
        let windows: Vec<Window> = lock(&self.windows).drain(..).collect();
        for w in windows {
            w.conn.close(1001, "agent shutting down");
        }
    }
}

/// A failed `vsc.call` (vscodeHub.js): a timeout and a closed window read as such; the window's
/// own error keeps its wire `code` and, with a code, its `data`.
fn call_error(e: RpcError) -> DoorError {
    match e.code.as_deref() {
        Some("ETIMEDOUT") => plain("vscode timeout"),
        Some("ECONNCLOSED") => plain("vscode window disconnected"),
        code => {
            let code = code.and_then(intern_code);
            DoorError {
                code,
                message: e.message,
                data: e.data.filter(|_| code.is_some()),
            }
        }
    }
}

/// The facade's view of the windows.
struct HubSink(Weak<Hub>);

impl MirrorSink for HubSink {
    fn has_window(&self, window: &str) -> bool {
        self.0
            .upgrade()
            .is_some_and(|h| h.conn_of(Some(window)).is_ok())
    }

    fn open(&self, window: &str, session: Value, buffer: String) -> Result<OpenFuture, String> {
        let hub = self.0.upgrade().ok_or("vscode window not connected")?;
        let conn = hub.conn_of(Some(window)).map_err(|e| e.message)?;
        let p = json!({"session": session, "buffer": buffer});
        let answer = conn.request("mirror.open", p, MIRROR_OPEN_TIMEOUT);
        Ok(Box::pin(async move { answer.await.map_err(|e| e.message) }))
    }

    fn data(&self, window: &str, id: &str, d: &str) {
        let conn = self.0.upgrade().and_then(|h| h.conn_of(Some(window)).ok());
        if let Some(conn) = conn {
            conn.notify("mirror.data", json!({"ptyId": id, "d": d}));
        }
    }

    fn exit(&self, window: &str, id: &str, exit_code: Option<i64>) {
        let conn = self.0.upgrade().and_then(|h| h.conn_of(Some(window)).ok());
        if let Some(conn) = conn {
            conn.notify("mirror.exit", json!({"ptyId": id, "exitCode": exit_code}));
        }
    }
}

// ---- the front door's `/vscode` connections (conn.rs) -----------------------------------------

/// `FrontDoorDeps.vscode`: the hub behind the front door's `VscodeHandler`.
pub(crate) struct HubHandler(pub(crate) Arc<Hub>);

/// A `/vscode` connection of the front door as an [`ExtConn`].
struct Ext(ConnHandle);

impl ExtConn for Ext {
    fn is_open(&self) -> bool {
        self.0.is_open()
    }

    fn request(&self, m: &str, p: Value, timeout: Duration) -> RequestFuture {
        self.0.request(m, Some(p), timeout)
    }

    fn notify(&self, ev: &str, p: Value) {
        self.0.notify(ev, p);
    }

    fn close(&self, code: u16, reason: &str) {
        self.0.close(code, reason);
    }
}

/// A request of window `window` (after its `hello`): answered on `conn` when done.
fn ext_request(hub: &Weak<Hub>, window: &str, conn: &ConnHandle, id: Value, m: String, p: Value) {
    let (hub, window, conn) = (hub.clone(), window.to_string(), conn.clone());
    tokio::spawn(async move {
        let reply = match hub.upgrade() {
            Some(hub) => hub.on_request(&window, &m, p).await,
            None => Err(plain("agent is shutting down")),
        };
        conn.respond(&id, &reply);
    });
}

impl crate::http::VscodeHandler for HubHandler {
    /// Registers the window; the connection then routes the window's requests, events and its
    /// close here.
    fn hello(&self, conn: ConnHandle, p: Value, _remote: &str) -> HelloResult {
        let ext: Arc<dyn ExtConn> = Arc::new(Ext(conn.clone()));
        let (result, seq) = self.0.hello(ext, &p)?;
        let window = text(p.get("windowId"), 200);
        let (hub, w) = (Arc::downgrade(&self.0), window.clone());
        conn.on_request(Arc::new(
            move |c: &ConnHandle, id: Value, m: String, p: Value| {
                ext_request(&hub, &w, c, id, m, p);
            },
        ));
        let (hub, w) = (Arc::downgrade(&self.0), window.clone());
        conn.on_event(Arc::new(move |ev: &str, p: Value| {
            if let Some(hub) = hub.upgrade() {
                hub.on_event(&w, ev, p);
            }
        }));
        let hub = Arc::downgrade(&self.0);
        conn.on_close(Box::new(move |_code: u16, _reason: &str| {
            if let Some(hub) = hub.upgrade() {
                hub.on_close(&window, seq);
            }
        }));
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    type Seen = Arc<Mutex<Vec<String>>>;

    struct FakeConn {
        open: AtomicBool,
        seen: Seen,
        answer: Result<Value, RpcError>,
    }

    impl ExtConn for FakeConn {
        fn is_open(&self) -> bool {
            self.open.load(Ordering::SeqCst)
        }
        fn request(&self, m: &str, _p: Value, _timeout: Duration) -> RequestFuture {
            self.seen.lock().unwrap().push(format!("req {m}"));
            let answer = self.answer.clone();
            Box::pin(async move { answer })
        }
        fn notify(&self, ev: &str, _p: Value) {
            self.seen.lock().unwrap().push(format!("evt {ev}"));
        }
        fn close(&self, code: u16, reason: &str) {
            self.open.store(false, Ordering::SeqCst);
            self.seen
                .lock()
                .unwrap()
                .push(format!("close {code} {reason}"));
        }
    }

    fn conn(seen: &Seen, answer: Result<Value, RpcError>) -> Arc<FakeConn> {
        Arc::new(FakeConn {
            open: AtomicBool::new(true),
            seen: Arc::clone(seen),
            answer,
        })
    }

    fn rpc_error(message: &str, code: &str) -> RpcError {
        RpcError {
            message: message.to_string(),
            code: Some(code.to_string()),
            data: Some(json!({"x": 1})),
        }
    }

    #[test]
    fn call_errors_keep_wire_codes() {
        let e = call_error(rpc_error("connection closed (a)", "ECONNCLOSED"));
        assert_eq!(
            (e.message.as_str(), e.code),
            ("vscode window disconnected", None)
        );
        let e = call_error(rpc_error("no such file", "E_NOTFOUND"));
        assert_eq!(
            (e.message.as_str(), e.code),
            ("no such file", Some("E_NOTFOUND"))
        );
        assert_eq!(e.data, Some(json!({"x": 1})));
        let e = call_error(rpc_error("boom", "ENOENT"));
        assert_eq!((e.code, e.data), (None, None));
    }

    fn hub() -> Arc<Hub> {
        let log = Log::with_debug(Arc::new(|_l: &str| {}), false);
        let pty = PtyFacade::new(None, log.clone(), None);
        Hub::new(log, pty, "1.0.0", None)
    }

    #[test]
    fn hello_replace_and_vsc_call() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let hub = hub();
            let seen: Seen = Arc::new(Mutex::new(Vec::new()));
            let e = hub
                .hello(conn(&seen, Ok(json!(1))), &json!({}))
                .unwrap_err();
            assert_eq!(e, "hello: windowId required");
            let first = conn(&seen, Ok(json!(1)));
            let p = json!({"windowId": "w1", "folders": ["a", 3, "b"], "focused": true});
            let (r, seq1) = hub.hello(first.clone(), &p).unwrap();
            assert_eq!(r, json!({"version": "1.0.0"}));
            let list = hub.window_list();
            assert_eq!(list[0]["name"], "VS Code");
            assert_eq!(list[0]["folders"], json!(["a", "b"]));
            let second = conn(
                &seen,
                Err(rpc_error("timeout: x.y (30000 ms)", "ETIMEDOUT")),
            );
            let (_, seq2) = hub.hello(second.clone(), &p).unwrap();
            assert!(!first.is_open());
            assert!(seen
                .lock()
                .unwrap()
                .contains(&"close 4409 replaced by a new connection".to_string()));
            hub.on_close("w1", seq1);
            assert_eq!(
                hub.window_list().len(),
                1,
                "a replaced connection's close is ignored"
            );
            let me = Caller::default();
            let r = hub
                .call("vsc.call", json!({"m": "x.y"}), &me)
                .await
                .unwrap();
            assert_eq!(r.unwrap_err().message, "vscode timeout");
            let r = hub
                .call("vsc.call", json!({"windowId": "w1"}), &me)
                .await
                .unwrap();
            assert_eq!(r.unwrap_err().message, "m (method name) required");
            let r = hub
                .call("vsc.call", json!({"windowId": "w2", "m": "a"}), &me)
                .await;
            assert_eq!(
                r.unwrap().unwrap_err().message,
                "vscode window not connected"
            );
            let r = hub.on_request("w1", "clipboard.info", json!({})).await;
            assert_eq!(r.unwrap_err().message, "clipboard not available");
            let r = hub.on_request("w1", "nope", json!({})).await;
            assert_eq!(r.unwrap_err().message, "unknown method: nope");
            hub.on_close("w1", seq2);
            assert!(hub.window_list().is_empty());
            assert!(hub.call("vsc.other", json!({}), &me).await.is_none());
        });
    }

    /// A clipboard that always reports `v`.
    fn fixed(v: Value) -> ClipFn {
        Arc::new(move || -> OpenFuture {
            let v = v.clone();
            Box::pin(async move { Ok(v) })
        })
    }

    #[test]
    fn clipboard_formats() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let hub = hub();
            let both = json!({"formats": ["UnicodeText", "Chromium internal source URL"]});
            hub.set_clipboard(Some(fixed(both)));
            let r = hub
                .on_request("w1", "clipboard.info", json!({}))
                .await
                .unwrap();
            assert_eq!(r["restorable"], true);
            hub.set_clipboard(Some(fixed(json!({"formats": ["PNG"]}))));
            let r = hub
                .on_request("w1", "clipboard.info", json!({}))
                .await
                .unwrap();
            assert_eq!(r, json!({"formats": ["PNG"], "restorable": false}));
            hub.set_clipboard(Some(fixed(json!({"formats": [], "restorable": false}))));
            let r = hub
                .on_request("w1", "clipboard.info", json!({}))
                .await
                .unwrap();
            assert_eq!(r["restorable"], false);
        });
    }
}
