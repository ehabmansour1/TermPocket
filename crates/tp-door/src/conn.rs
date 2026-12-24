//! The symmetric JSON-RPC of a socket (m67 §6.5; rpc.js): `req {id, m, p?}`, `res {id, ok,
//! r | e, code?, data?}`, `evt {ev, p?}` over a [`WsTransport`]. Valid ids are finite numbers or
//! strings of 1-64 characters; binary and malformed frames are ignored; a missing `p` is `{}`.
//! Requests we send time out with `timeout: <m> (<ms> ms)` and fail on close with
//! `connection closed (<m>)`.
//!
//! One driver task per socket handles the inbound messages strictly in order. Before
//! authentication a "first message" hook (gate.rs) sees every frame, malformed ones included.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, oneshot, watch};

use crate::door::Reply;
use crate::lines::{code_ok, echo_id};
use crate::log::Log;
use crate::util::{js_len, lock};
use crate::wscodec::{Inbound, OutQueue, WsTransport};

/// The sending side of a socket, as the bus writes replies onto it.
pub(crate) type ConnOut = OutQueue;
/// rpc.js `DEFAULT_REQUEST_TIMEOUT_MS`.
#[cfg_attr(not(test), allow(dead_code))] // WP6 (vscodehub: door → extension requests)
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a socket marked to close after its reply waits for that reply.
const CLOSE_AFTER_FALLBACK: Duration = Duration::from_secs(1);

/// A failed request we sent: the peer's error (`code` only when it is a wire code), or
/// `ETIMEDOUT` / `ECONNCLOSED` as rpc.js names them.
#[cfg_attr(not(test), allow(dead_code))] // code/data: read by WP6 (vscodehub)
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RpcError {
    pub message: String,
    pub code: Option<String>,
    pub data: Option<Value>,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl RpcError {
    fn local(message: String, code: &str) -> RpcError {
        RpcError {
            message,
            code: Some(code.to_string()),
            data: None,
        }
    }

    fn closed(m: &str) -> RpcError {
        RpcError::local(format!("connection closed ({m})"), "ECONNCLOSED")
    }
}

/// `(conn, id, m, p)` of a request; the handler answers with [`ConnHandle::respond`].
pub(crate) type RequestFn = Arc<dyn Fn(&ConnHandle, Value, String, Value) + Send + Sync>;
/// `(ev, p)` of an event.
pub(crate) type EventFn = Arc<dyn Fn(&str, Value) + Send + Sync>;
/// `(code, reason)` once the socket closed (pending requests already failed).
pub(crate) type CloseFn = Box<dyn FnOnce(u16, &str) + Send>;
/// The answer to a request we sent (already queued when this is returned).
pub(crate) type RequestFuture = Pin<Box<dyn Future<Output = Result<Value, RpcError>> + Send>>;
/// Resolves once the socket closed.
pub(crate) type ClosedFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
/// The pre-authentication hook: every frame (None: binary or malformed) until it returns `Done`.
pub(crate) type FirstFn = Box<dyn FnMut(&ConnHandle, Option<Frame>) -> First + Send>;

/// What the first-message hook wants next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum First {
    /// Give it the next frame too (a `/vscode` challenge was answered).
    Keep,
    /// The hook is done; later frames go to the handlers (or nowhere, see `ignore_input`).
    Done,
}

/// A well-formed frame (rpc.js `parseFrame`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Frame {
    Req {
        id: Value,
        m: String,
        p: Option<Value>,
    },
    Res {
        id: Value,
        ok: bool,
        msg: Map<String, Value>,
    },
    Evt {
        ev: String,
        p: Option<Value>,
    },
}

fn valid_id(id: &Value) -> bool {
    match id {
        Value::Number(_) => true,
        Value::String(s) => (1..=64).contains(&js_len(s)),
        _ => false,
    }
}

/// rpc.js `parseFrame` of a text message.
pub(crate) fn parse_frame(text: &str) -> Option<Frame> {
    let text = tp_ipc::frame::scrub_lone_surrogates(text);
    let Ok(Value::Object(mut msg)) = serde_json::from_str::<Value>(&text) else {
        return None;
    };
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    match msg.get("t").and_then(Value::as_str) {
        Some("req") => {
            let m = msg.get("m").and_then(Value::as_str).unwrap_or_default();
            let m = m.to_string();
            if !valid_id(&id) || m.is_empty() {
                return None;
            }
            let p = msg.remove("p");
            Some(Frame::Req { id, m, p })
        }
        Some("res") => {
            let ok = msg.get("ok").and_then(Value::as_bool)?;
            if !valid_id(&id) {
                return None;
            }
            Some(Frame::Res { id, ok, msg })
        }
        Some("evt") => {
            let ev = msg.get("ev").and_then(Value::as_str).unwrap_or_default();
            let ev = ev.to_string();
            if ev.is_empty() {
                return None;
            }
            let p = msg.remove("p");
            Some(Frame::Evt { ev, p })
        }
        _ => None,
    }
}

fn text_of(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "null".to_string())
}

/// `{"t":"res","id","ok":true,"r"}` with `r` already serialised (key order as rpc.js).
pub(crate) fn res_ok_text(id: &Value, r_json: &str) -> String {
    let id = text_of(&echo_id(id));
    format!("{{\"t\":\"res\",\"id\":{id},\"ok\":true,\"r\":{r_json}}}")
}

/// A response frame for a reply (`code` only when it is a wire code, `data` only with a code).
pub(crate) fn res_text(id: &Value, reply: &Reply) -> String {
    match reply {
        Ok(r) => res_ok_text(id, &text_of(r)),
        Err(e) => {
            let id = text_of(&echo_id(id));
            let mut out = format!("{{\"t\":\"res\",\"id\":{id},\"ok\":false,\"e\":");
            out.push_str(&text_of(&Value::from(e.message.as_str())));
            if let Some(code) = e.code.filter(|c| code_ok(c)) {
                out.push_str(",\"code\":");
                out.push_str(&text_of(&Value::from(code)));
                if let Some(data) = &e.data {
                    out.push_str(",\"data\":");
                    out.push_str(&text_of(data));
                }
            }
            out.push('}');
            out
        }
    }
}

/// `{"t":"evt","ev","p"}`.
pub(crate) fn evt_text(ev: &str, p: &Value) -> String {
    let ev = text_of(&Value::from(ev));
    format!("{{\"t\":\"evt\",\"ev\":{ev},\"p\":{}}}", text_of(p))
}

fn req_text(id: u64, m: &str, p: Option<&Value>) -> String {
    let m = text_of(&Value::from(m));
    match p {
        Some(p) => {
            let p = text_of(p);
            format!("{{\"t\":\"req\",\"id\":{id},\"m\":{m},\"p\":{p}}}")
        }
        None => format!("{{\"t\":\"req\",\"id\":{id},\"m\":{m}}}"),
    }
}

struct Pending {
    m: String,
    tx: oneshot::Sender<Result<Value, RpcError>>,
}

struct ConnInner {
    id: u64,
    label: String,
    log: Log,
    out: OutQueue,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, Pending>>,
    request_fn: Mutex<Option<RequestFn>>,
    event_fns: Mutex<Vec<EventFn>>,
    close_fns: Mutex<Vec<CloseFn>>,
    first: Mutex<Option<FirstFn>>,
    ignore: AtomicBool,
    close_after: Mutex<Option<(u16, String)>>,
    /// `Some((code, reason))` once the socket closed.
    closed: watch::Sender<Option<(u16, String)>>,
}

/// One socket's RPC connection (cheap to clone).
#[derive(Clone)]
pub(crate) struct ConnHandle {
    inner: Arc<ConnInner>,
}

static NEXT_CONN: AtomicU64 = AtomicU64::new(1);

impl ConnHandle {
    /// Starts the RPC over a transport; `label` prefixes its debug lines (`phone:1.2.3.4`).
    pub(crate) fn start(t: WsTransport, label: &str, log: Log) -> ConnHandle {
        let (closed, _) = watch::channel(None);
        let conn = ConnHandle {
            inner: Arc::new(ConnInner {
                id: NEXT_CONN.fetch_add(1, Ordering::SeqCst),
                label: label.to_string(),
                log,
                out: t.out,
                next_id: AtomicU64::new(1),
                pending: Mutex::new(HashMap::new()),
                request_fn: Mutex::new(None),
                event_fns: Mutex::new(Vec::new()),
                close_fns: Mutex::new(Vec::new()),
                first: Mutex::new(None),
                ignore: AtomicBool::new(false),
                close_after: Mutex::new(None),
                closed,
            }),
        };
        tokio::spawn(conn.clone().drive(t.inbound));
        conn
    }

    /// A process-unique number of this connection.
    pub(crate) fn id(&self) -> u64 {
        self.inner.id
    }

    /// ws `readyState === OPEN`.
    pub(crate) fn is_open(&self) -> bool {
        self.inner.out.is_open()
    }

    /// The socket closed (its close handlers ran or are running).
    pub(crate) fn is_closed(&self) -> bool {
        self.inner.closed.borrow().is_some()
    }

    /// ws `bufferedAmount`.
    pub(crate) fn buffered(&self) -> usize {
        self.inner.out.buffered()
    }

    /// The outbound queue (the bus writes forwarded replies onto it).
    pub(crate) fn out(&self) -> ConnOut {
        self.inner.out.clone()
    }

    /// A text frame; false when the socket is not open.
    pub(crate) fn send_text(&self, text: String) -> bool {
        self.inner.out.text(Bytes::from(text))
    }

    /// A JSON frame as is (rpc.js `sendJson`).
    #[allow(dead_code)] // WP6 (vscodehub)
    pub(crate) fn send_json(&self, v: &Value) -> bool {
        self.send_text(text_of(v))
    }

    /// A binary frame, never compressed.
    #[allow(dead_code)] // the screen frames go out through clients.rs (send_frame)
    pub(crate) fn send_binary(&self, data: Bytes) -> bool {
        self.inner.out.binary(data)
    }

    /// An event `{"t":"evt","ev","p"}`.
    pub(crate) fn notify(&self, ev: &str, p: Value) -> bool {
        self.send_text(evt_text(ev, &p))
    }

    /// The response to request `id`.
    pub(crate) fn respond(&self, id: &Value, reply: &Reply) {
        self.send_text(res_text(id, reply));
        self.after_reply();
    }

    /// A success response whose `r` is already serialised (key order kept).
    pub(crate) fn respond_raw(&self, id: &Value, r_json: &str) {
        self.send_text(res_ok_text(id, r_json));
        self.after_reply();
    }

    fn after_reply(&self) {
        let next = lock(&self.inner.close_after).take();
        if let Some((code, reason)) = next {
            self.close(code, &reason);
        }
    }

    /// Closes the socket right after the next response goes out (a device revoking itself
    /// gets its answer), at the latest after 1 s.
    pub(crate) fn close_after_reply(&self, code: u16, reason: &str) {
        *lock(&self.inner.close_after) = Some((code, reason.to_string()));
        let me = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(CLOSE_AFTER_FALLBACK).await;
            me.after_reply();
        });
    }

    /// Sends a request now; the future is its answer (timeout `timeout`).
    #[cfg_attr(not(test), allow(dead_code))] // WP6 (vscodehub: mirror.open, …)
    pub(crate) fn request(&self, m: &str, p: Option<Value>, timeout: Duration) -> RequestFuture {
        if self.is_closed() || !self.is_open() {
            let err = RpcError::closed(m);
            return Box::pin(async move { Err::<Value, RpcError>(err) });
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        let entry = Pending {
            m: m.to_string(),
            tx,
        };
        lock(&self.inner.pending).insert(id, entry);
        if !self.send_text(req_text(id, m, p.as_ref())) {
            lock(&self.inner.pending).remove(&id);
            let err = RpcError::closed(m);
            return Box::pin(async move { Err::<Value, RpcError>(err) });
        }
        let inner = Arc::clone(&self.inner);
        let m = m.to_string();
        Box::pin(async move {
            match tokio::time::timeout(timeout, rx).await {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => Err(RpcError::closed(&m)),
                Err(_) => {
                    lock(&inner.pending).remove(&id);
                    let ms = timeout.as_millis();
                    Err(RpcError::local(
                        format!("timeout: {m} ({ms} ms)"),
                        "ETIMEDOUT",
                    ))
                }
            }
        })
    }

    /// The request handler (one; a later call replaces it).
    pub(crate) fn on_request(&self, f: RequestFn) {
        if !self.is_closed() {
            *lock(&self.inner.request_fn) = Some(f);
        }
    }

    /// An event handler (several may be registered).
    #[cfg_attr(not(test), allow(dead_code))] // WP6 (vscodehub: extension events)
    pub(crate) fn on_event(&self, f: EventFn) {
        if !self.is_closed() {
            lock(&self.inner.event_fns).push(f);
        }
    }

    /// Runs `f(code, reason)` once the socket closed; registered after the close it runs soon
    /// with `(1006, "")`.
    pub(crate) fn on_close(&self, f: CloseFn) {
        {
            let mut fns = lock(&self.inner.close_fns);
            if !self.is_closed() {
                fns.push(f);
                return;
            }
        }
        tokio::spawn(async move { f(1006, "") });
    }

    /// Resolves once the socket closed.
    pub(crate) fn closed(&self) -> ClosedFuture {
        let mut rx = self.inner.closed.subscribe();
        Box::pin(async move {
            let _ = rx.wait_for(Option::is_some).await;
        })
    }

    /// The pre-authentication hook (gate.rs).
    pub(crate) fn set_first(&self, f: FirstFn) {
        *lock(&self.inner.first) = Some(f);
    }

    /// Later frames are dropped unread (a refused or pairing socket).
    pub(crate) fn ignore_input(&self) {
        self.inner.ignore.store(true, Ordering::SeqCst);
        lock(&self.inner.first).take();
    }

    /// ws `close(code, reason)` (only the first close counts).
    pub(crate) fn close(&self, code: u16, reason: &str) {
        self.inner.out.close(code, reason);
    }

    /// ws `terminate()`.
    pub(crate) fn terminate(&self) {
        self.inner.out.terminate();
    }

    fn debug(&self, msg: &str) {
        let line = format!("{}: {msg}", self.inner.label);
        self.inner.log.debug(&line);
    }

    async fn drive(self, mut inbound: mpsc::Receiver<Inbound>) {
        let (code, reason) = loop {
            match inbound.recv().await {
                Some(Inbound::Text(text)) => self.on_frame(parse_frame(&text)),
                Some(Inbound::Binary(_)) => self.on_frame(None),
                Some(Inbound::Closed(code, reason)) => break (code, reason),
                None => break (1006, String::new()),
            }
        };
        self.finish(code, &reason);
    }

    fn on_frame(&self, frame: Option<Frame>) {
        if self.inner.ignore.load(Ordering::SeqCst) {
            return;
        }
        let first = lock(&self.inner.first).take();
        if let Some(mut f) = first {
            if f(self, frame) == First::Keep && !self.inner.ignore.load(Ordering::SeqCst) {
                let mut slot = lock(&self.inner.first);
                if slot.is_none() {
                    *slot = Some(f);
                }
            }
            return;
        }
        let Some(frame) = frame else {
            self.debug("ignored malformed frame");
            return;
        };
        match frame {
            Frame::Req { id, m, p } => {
                let p = p.unwrap_or_else(|| json!({}));
                let handler = lock(&self.inner.request_fn).clone();
                match handler {
                    Some(h) => h(self, id, m, p),
                    None => {
                        let e = crate::door::unknown(&m);
                        self.respond(&id, &Err(e));
                    }
                }
            }
            Frame::Res { id, ok, msg } => self.on_response(&id, ok, &msg),
            Frame::Evt { ev, p } => {
                let p = p.unwrap_or_else(|| json!({}));
                let handlers = lock(&self.inner.event_fns).clone();
                for h in handlers {
                    h(&ev, p.clone());
                }
            }
        }
    }

    fn on_response(&self, id: &Value, ok: bool, msg: &Map<String, Value>) {
        let whole = |f: &f64| f.fract() == 0.0 && *f >= 1.0 && *f < 9.0e15;
        let key = id.as_f64().filter(whole);
        let Some(key) = key.map(|f| f as u64) else {
            return;
        };
        let Some(entry) = lock(&self.inner.pending).remove(&key) else {
            return;
        };
        let result = if ok {
            Ok(msg.get("r").cloned().unwrap_or(Value::Null))
        } else {
            let e = msg.get("e").and_then(Value::as_str);
            let e = e.filter(|e| !e.is_empty());
            let code = msg.get("code").and_then(Value::as_str);
            let code = code.filter(|c| code_ok(c));
            Err(RpcError {
                message: e.unwrap_or("request failed").to_string(),
                code: code.map(str::to_string),
                data: code.and_then(|_| msg.get("data").cloned()),
            })
        };
        let _ = entry.tx.send(result);
    }

    fn finish(&self, code: u16, reason: &str) {
        let closed = Some((code, reason.to_string()));
        self.inner.closed.send_replace(closed);
        self.inner.ignore.store(true, Ordering::SeqCst);
        let pending: Vec<Pending> = lock(&self.inner.pending).drain().map(|(_, p)| p).collect();
        for p in pending {
            let _ = p.tx.send(Err(RpcError::closed(&p.m)));
        }
        lock(&self.inner.first).take();
        lock(&self.inner.request_fn).take();
        lock(&self.inner.event_fns).clear();
        lock(&self.inner.close_after).take();
        let fns: Vec<CloseFn> = std::mem::take(&mut *lock(&self.inner.close_fns));
        for f in fns {
            f(code, reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::door::DoorError;
    use crate::wscodec::{pipe, Out, PipeEnd};

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// A connection over a pipe: the test plays the wire.
    fn conn() -> (ConnHandle, PipeEnd) {
        let (t, end) = pipe();
        (
            ConnHandle::start(t, "test", Log::new(Arc::new(|_: &str| {}))),
            end,
        )
    }

    async fn sent(end: &mut PipeEnd) -> Value {
        match end.rx.recv().await {
            Some(Out::Text(b)) => serde_json::from_slice(&b).unwrap(),
            other => panic!("expected a text frame, got {other:?}"),
        }
    }

    async fn feed(end: &PipeEnd, text: &str) {
        let text = Inbound::Text(text.to_string());
        end.inbound.send(text).await.unwrap();
    }

    #[test]
    fn frames_parse_as_rpc_js() {
        assert!(matches!(
            parse_frame(r#"{"t":"req","id":1,"m":"a"}"#),
            Some(Frame::Req { .. })
        ));
        assert!(parse_frame(r#"{"t":"req","id":"x","m":"a","p":[]}"#).is_some());
        assert!(parse_frame(r#"{"t":"res","id":2.5,"ok":false}"#).is_some());
        assert!(matches!(
            parse_frame(r#"{"t":"evt","ev":"e"}"#),
            Some(Frame::Evt { .. })
        ));
        let long = format!(r#"{{"t":"req","id":"{}","m":"a"}}"#, "x".repeat(65));
        for bad in [
            "nope",
            "[]",
            "null",
            r#"{"t":"req","id":null,"m":"a"}"#,
            r#"{"t":"req","id":"","m":"a"}"#,
            r#"{"t":"req","id":1,"m":""}"#,
            r#"{"t":"req","id":1}"#,
            r#"{"t":"res","id":1,"ok":"yes"}"#,
            r#"{"t":"evt","ev":""}"#,
            r#"{"t":"other","id":1}"#,
            long.as_str(),
        ] {
            assert_eq!(parse_frame(bad), None, "{bad}");
        }
        // A lone surrogate escape is accepted, as JSON.parse does.
        let lone = parse_frame(r#"{"t":"evt","ev":"e","p":"\ud800"}"#);
        assert!(lone.is_some());
    }

    #[test]
    fn response_frames_in_rpc_js_order() {
        let id = json!(7.0);
        let want = r#"{"t":"res","id":7,"ok":true,"r":{"a":1}}"#;
        assert_eq!(res_text(&id, &Ok(json!({"a": 1}))), want);
        let e = DoorError {
            code: Some("E_BUSY"),
            message: "busy".into(),
            data: Some(json!(3)),
        };
        let want = r#"{"t":"res","id":"x","ok":false,"e":"busy","code":"E_BUSY","data":3}"#;
        assert_eq!(res_text(&json!("x"), &Err(e)), want);
        let e = DoorError {
            code: Some("ENOENT"),
            message: "gone".into(),
            data: Some(json!(3)),
        };
        let gone = r#"{"t":"res","id":1,"ok":false,"e":"gone"}"#;
        assert_eq!(res_text(&json!(1), &Err(e)), gone);
        let data = r#"{"t":"evt","ev":"pty.data","p":{}}"#;
        assert_eq!(evt_text("pty.data", &json!({})), data);
        assert_eq!(req_text(3, "m", None), r#"{"t":"req","id":3,"m":"m"}"#);
    }

    #[test]
    fn requests_events_and_unknown_methods() {
        rt().block_on(async {
            let (c, mut end) = conn();
            let seen: Arc<Mutex<Vec<String>>> = Arc::default();
            let s2 = Arc::clone(&seen);
            let push = move |ev: &str, p: Value| lock(&s2).push(format!("{ev} {p}"));
            c.on_event(Arc::new(push));
            // No handler yet: unknown method, p defaulted.
            feed(&end, r#"{"t":"req","id":1,"m":"x.y"}"#).await;
            let r = sent(&mut end).await;
            let want = json!({"t":"res","id":1,"ok":false,"e":"unknown method: x.y"});
            assert_eq!(r, want);
            c.on_request(Arc::new(
                |c: &ConnHandle, id: Value, m: String, p: Value| {
                    c.respond(&id, &Ok(json!({"m": m, "p": p})));
                },
            ));
            feed(&end, r#"{"t":"req","id":"a","m":"echo"}"#).await;
            assert_eq!(sent(&mut end).await["r"], json!({"m": "echo", "p": {}}));
            feed(&end, r#"{"t":"evt","ev":"hello","p":[1]}"#).await;
            feed(&end, "garbage").await;
            end.inbound.send(Inbound::Binary(vec![1])).await.unwrap();
            // Our request, answered with a wire error.
            let fut = c.request("ext.op", Some(json!({"q": 1})), REQUEST_TIMEOUT);
            let req = sent(&mut end).await;
            assert_eq!(req, json!({"t":"req","id":1,"m":"ext.op","p":{"q":1}}));
            let res = r#"{"t":"res","id":1,"ok":false,"e":"no","code":"E_X","data":5}"#;
            feed(&end, res).await;
            let err = fut.await.unwrap_err();
            assert_eq!(err.message, "no");
            assert_eq!(err.code.as_deref(), Some("E_X"));
            assert_eq!(err.data, Some(json!(5)));
            assert_eq!(lock(&seen).clone(), vec!["hello [1]".to_string()]);
        });
    }

    #[test]
    fn timeouts_and_close() {
        rt().block_on(async {
            let (c, mut end) = conn();
            let fut = c.request("slow", None, Duration::from_millis(20));
            let _ = sent(&mut end).await;
            let err = fut.await.unwrap_err();
            assert_eq!(err.message, "timeout: slow (20 ms)");
            let pending = c.request("never", None, REQUEST_TIMEOUT);
            let _ = sent(&mut end).await;
            let got: Arc<Mutex<Vec<(u16, String)>>> = Arc::default();
            let g2 = Arc::clone(&got);
            let hook = move |code: u16, reason: &str| lock(&g2).push((code, reason.to_string()));
            c.on_close(Box::new(hook));
            let bye = Inbound::Closed(4000, "bye".into());
            end.inbound.send(bye).await.unwrap();
            let err = pending.await.unwrap_err();
            assert_eq!(err.message, "connection closed (never)");
            c.closed().await;
            assert_eq!(lock(&got).clone(), vec![(4000, "bye".to_string())]);
            // A late on_close runs with 1006.
            let (tx, rx) = oneshot::channel();
            c.on_close(Box::new(move |code: u16, _: &str| {
                let _ = tx.send(code);
            }));
            assert_eq!(rx.await.unwrap(), 1006);
            assert!(c.request("x", None, REQUEST_TIMEOUT).await.is_err());
        });
    }

    #[test]
    fn the_first_hook_sees_everything_until_done() {
        rt().block_on(async {
            let (c, mut end) = conn();
            let seen: Arc<Mutex<Vec<bool>>> = Arc::default();
            let s2 = Arc::clone(&seen);
            c.set_first(Box::new(move |c: &ConnHandle, f: Option<Frame>| {
                let mut s = lock(&s2);
                s.push(f.is_some());
                if s.len() < 2 {
                    return First::Keep;
                }
                let answer = |c: &ConnHandle, id: Value, _m: String, _p: Value| {
                    c.respond(&id, &Ok(json!(1)));
                };
                c.on_request(Arc::new(answer));
                First::Done
            }));
            feed(&end, "not json").await;
            feed(&end, r#"{"t":"req","id":1,"m":"auth"}"#).await;
            feed(&end, r#"{"t":"req","id":2,"m":"next"}"#).await;
            assert_eq!(sent(&mut end).await["id"], json!(2));
            assert_eq!(lock(&seen).clone(), vec![false, true]);
            c.ignore_input();
            feed(&end, r#"{"t":"req","id":3,"m":"next"}"#).await;
            c.close(1000, "done");
            match end.rx.recv().await {
                Some(Out::Close(code, reason)) => assert_eq!((code, reason), (1000, "done".into())),
                other => panic!("expected the close, got {other:?}"),
            }
        });
    }

    #[test]
    fn close_after_reply() {
        rt().block_on(async {
            let (c, mut end) = conn();
            c.close_after_reply(4401, "revoked");
            c.respond(&json!(9), &Ok(json!(true)));
            assert_eq!(sent(&mut end).await["id"], json!(9));
            match end.rx.recv().await {
                Some(Out::Close(code, _)) => assert_eq!(code, 4401),
                other => panic!("expected the close, got {other:?}"),
            }
        });
    }
}
