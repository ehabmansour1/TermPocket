//! Remote input (m67 §5.6; screen.js:614-714, 820-898): `input.mouse`, `input.key`,
//! `input.keyraw`, `input.releaseAll`, `input.text`. Each client's input runs strictly in arrival
//! order (one queue per client, reserved when the call arrives); the keys and buttons a client
//! holds down are tracked and released on `screen.stop`, when the client closes and on dispose.
//! Also the monitor list both input and the screen stream use (5 s cache).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::{oneshot, watch};

use crate::door::{DoorError, Reply, ReplyFuture};
use crate::helper::{DryRun, Helper};
use crate::jsonfile::OValue;
use crate::keys::{
    rect_of, resolve_key, resolve_key_code, to_desktop_pixels, virtual_desktop, RawKey,
};
use crate::log::Log;
use crate::params::{
    absent, clamp, invalid, num, obj, onum, opt_enum, opt_integer, ostr, params_object, plain,
};
use crate::util::{js_len, lock};

const MONITOR_CACHE: Duration = Duration::from_secs(5);
const OP_TIMEOUT: Duration = Duration::from_secs(5);
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
const TEXT_MAX_CHARS: usize = 20_000;
const SCROLL_MAX_NOTCHES: f64 = 100.0;
const MOUSE_ACTIONS: &[&str] = &["move", "click", "dblclick", "down", "up", "scroll"];
const MOUSE_BUTTONS: &[&str] = &["left", "right", "middle"];
/// Monitor -1: the whole virtual desktop.
pub(crate) const VIRTUAL_DESKTOP: i64 = -1;
pub(crate) const MAX_MONITOR_INDEX: i64 = 64;
/// Dispose waits this long for the releases.
const DISPOSE_WAIT: Duration = Duration::from_secs(2);

/// A client socket of a Node link (its `client.id`; ids are only unique per link).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Client {
    pub(crate) link: u64,
    pub(crate) id: String,
}

/// `monitor` of a call: `-1..64`, default `def`.
pub(crate) fn monitor_param(p: &Value, def: i64) -> Result<i64, DoorError> {
    opt_integer(p, "monitor", def, VIRTUAL_DESKTOP, MAX_MONITOR_INDEX)
}

/// The checked arguments of `input.mouse`.
struct MouseArgs {
    monitor: i64,
    x: f64,
    y: f64,
    action: &'static str,
    button: &'static str,
    delta: f64,
    delta_x: f64,
}

/// A finite number param.
fn finite(p: &Value, k: &str) -> Option<f64> {
    p.get(k).and_then(Value::as_f64).filter(|n| n.is_finite())
}

fn mouse_args(p: &Value) -> Result<MouseArgs, DoorError> {
    let monitor = monitor_param(p, 0)?;
    let (Some(x), Some(y)) = (finite(p, "x"), finite(p, "y")) else {
        let k = if finite(p, "x").is_none() { "x" } else { "y" };
        return Err(invalid(&format!("{k} must be a number (0..1)")));
    };
    let action = opt_enum(p, "action", MOUSE_ACTIONS, None)?;
    let button = opt_enum(p, "button", MOUSE_BUTTONS, Some("left"))?;
    let (mut delta, mut delta_x) = (0.0, 0.0);
    if action == "scroll" {
        let has_y = !absent(p.get("delta"));
        let has_x = !absent(p.get("deltaX"));
        if !has_y && !has_x {
            return Err(invalid("delta must be a number for scroll (or deltaX)"));
        }
        let lim = SCROLL_MAX_NOTCHES;
        if has_y {
            let Some(d) = finite(p, "delta") else {
                return Err(invalid("delta must be a number for scroll"));
            };
            delta = clamp(d, -lim, lim);
        }
        if has_x {
            let Some(d) = finite(p, "deltaX") else {
                return Err(invalid("deltaX must be a number"));
            };
            delta_x = clamp(d, -lim, lim);
        }
    }
    Ok(MouseArgs {
        monitor,
        x,
        y,
        action,
        button,
        delta,
        delta_x,
    })
}

/// A reply that is ready now.
pub(crate) fn ready(reply: Reply) -> ReplyFuture {
    Box::pin(std::future::ready(reply))
}

// ---- monitors ----------------------------------------------------------------------------

/// The helper's monitor list, cached 5 s; fetches are serialized (a caller that waited for a
/// fetch uses its result).
pub(crate) struct Monitors {
    helper: Arc<Helper>,
    cache: Mutex<Option<(Vec<Value>, Instant)>>,
    fetching: tokio::sync::Mutex<()>,
}

impl Monitors {
    pub(crate) fn new(helper: Arc<Helper>) -> Monitors {
        Monitors {
            helper,
            cache: Mutex::new(None),
            fetching: tokio::sync::Mutex::new(()),
        }
    }

    /// The list (`fresh`: never the cache).
    pub(crate) async fn get(&self, fresh: bool) -> Result<Vec<Value>, String> {
        if !fresh {
            let cached = lock(&self.cache).clone();
            if let Some((list, at)) = cached {
                if at.elapsed() < MONITOR_CACHE {
                    return Ok(list);
                }
            }
        }
        let asked = Instant::now();
        let _turn = self.fetching.lock().await;
        let cached = lock(&self.cache).clone();
        if let Some((list, at)) = cached {
            if at >= asked {
                return Ok(list);
            }
        }
        let listed = self.helper.call("monitors", json!({}), LIST_TIMEOUT).await;
        match listed? {
            Value::Array(list) if !list.is_empty() => {
                *lock(&self.cache) = Some((list.clone(), Instant::now()));
                Ok(list)
            }
            _ => Err("no monitors reported".to_string()),
        }
    }

    /// A monitor by index (-1: the virtual desktop); an index past the list refreshes it first
    /// (a monitor may have been plugged in).
    pub(crate) async fn resolve(&self, index: i64) -> Result<Value, String> {
        let mut list = self.get(false).await?;
        if index == VIRTUAL_DESKTOP {
            return Ok(virtual_desktop(&list));
        }
        let at = usize::try_from(index).unwrap_or(usize::MAX);
        if at >= list.len() {
            list = self.get(true).await?;
        }
        match list.get(at) {
            Some(m) if !m.is_null() => Ok(m.clone()),
            _ => Err(format!("no such monitor: {index} (have {})", list.len())),
        }
    }
}

// ---- input -------------------------------------------------------------------------------

/// What a client holds down: keys in press order, buttons in the order pressed.
#[derive(Default)]
struct Held {
    keys: Vec<RawKey>,
    buttons: Vec<&'static str>,
}

/// One client's input queue: the last reserved turn's completion, and how many turns are
/// reserved.
struct Queue {
    tail: Option<oneshot::Receiver<()>>,
    pending: usize,
}

#[derive(Default)]
struct State {
    queues: HashMap<Client, Queue>,
    held: HashMap<Client, Held>,
    /// Closed clients with input still queued: it is skipped (except the release).
    closed: HashSet<Client>,
    /// Releases in flight (close, stop, dispose): done flags.
    releases: Vec<(u64, watch::Receiver<bool>)>,
    next_release: u64,
}

/// A reserved turn of a client's queue: finishing (or dropping) it lets the next one run.
struct Turn {
    input: Arc<Input>,
    client: Client,
    done: Option<oneshot::Sender<()>>,
}

impl Drop for Turn {
    fn drop(&mut self) {
        drop(self.done.take());
        let mut st = lock(&self.input.state);
        let empty = match st.queues.get_mut(&self.client) {
            Some(q) => {
                q.pending = q.pending.saturating_sub(1);
                q.pending == 0
            }
            None => false,
        };
        if empty {
            st.queues.remove(&self.client);
            st.closed.remove(&self.client);
        }
    }
}

/// The input methods.
pub(crate) struct Input {
    me: Weak<Input>,
    helper: Arc<Helper>,
    dry: Arc<DryRun>,
    log: Log,
    pub(crate) monitors: Arc<Monitors>,
    state: Mutex<State>,
}

/// The methods this module answers.
pub(crate) const METHODS: &[&str] = &[
    "input.mouse",
    "input.key",
    "input.keyraw",
    "input.releaseAll",
    "input.text",
];

impl Input {
    /// One helper op of an input method.
    async fn op(&self, op: &str, args: Value, timeout: Duration) -> Reply {
        self.helper.call(op, args, timeout).await.map_err(plain)
    }

    pub(crate) fn new(helper: Arc<Helper>, dry: Arc<DryRun>, log: &Log) -> Arc<Input> {
        let monitors = Arc::new(Monitors::new(Arc::clone(&helper)));
        Arc::new_cyclic(|me| Input {
            me: me.clone(),
            helper,
            dry,
            log: log.scope("screen"),
            monitors,
            state: Mutex::new(State::default()),
        })
    }

    /// One input method, its turn reserved now (`None`: not an input method). `client`: the
    /// calling socket (`None`: run at once, untracked).
    pub(crate) fn dispatch(
        &self,
        m: &str,
        p: Value,
        client: Option<Client>,
    ) -> Option<ReplyFuture> {
        let me = self.me.upgrade()?;
        let p = params_object(p);
        let fut = match m {
            "input.mouse" => me.mouse(p, client),
            "input.key" => me.key(p, client),
            "input.keyraw" => me.keyraw(p, client),
            "input.releaseAll" => {
                let job = me.serialized(client.clone(), false, move |me| async move {
                    let c = client.as_ref();
                    me.release_held(c, "input.releaseAll", true, Some(p)).await
                });
                Box::pin(async move { job.await.map(|_| Value::Bool(true)) })
            }
            "input.text" => me.text(p, client),
            _ => return None,
        };
        Some(fut)
    }

    fn mouse(self: Arc<Self>, p: Value, client: Option<Client>) -> ReplyFuture {
        let a = match mouse_args(&p) {
            Ok(a) => a,
            Err(e) => return ready(Err(e)),
        };
        let tracked = client.clone();
        self.serialized(client, false, move |me| async move {
            let mon = me.monitors.resolve(a.monitor).await.map_err(plain)?;
            let (px, py) = to_desktop_pixels(rect_of(&mon), a.x, a.y);
            me.track_button(tracked.as_ref(), a.button, a.action);
            if me.dry.active() {
                let resolved = obj(vec![
                    ("monitor", onum(a.monitor as f64)),
                    ("x", onum(px)),
                    ("y", onum(py)),
                    ("action", ostr(a.action)),
                    ("button", ostr(a.button)),
                    ("delta", onum(a.delta)),
                    ("deltaX", onum(a.delta_x)),
                ]);
                me.dry.record("input.mouse", &p, &resolved);
                return Ok(Value::Bool(true));
            }
            let args = json!({"x": num(px), "y": num(py), "action": a.action,
                "button": a.button, "delta": num(a.delta), "deltaX": num(a.delta_x)});
            me.op("mouse", args, OP_TIMEOUT).await?;
            Ok(Value::Bool(true))
        })
    }

    fn key(self: Arc<Self>, p: Value, client: Option<Client>) -> ReplyFuture {
        let resolved = match resolve_key(p.get("key"), p.get("mods")) {
            Ok(r) => r,
            Err(e) => return ready(Err(e)),
        };
        self.serialized(client, false, move |me| async move {
            if me.dry.active() {
                me.dry.record("input.key", &p, &resolved.to_ovalue());
                return Ok(Value::Bool(true));
            }
            let args = resolved.to_value();
            me.op("key", args, OP_TIMEOUT).await?;
            Ok(Value::Bool(true))
        })
    }

    fn keyraw(self: Arc<Self>, p: Value, client: Option<Client>) -> ReplyFuture {
        let code = match p.get("code").and_then(Value::as_str) {
            Some(c) if !c.is_empty() => c.to_string(),
            _ => {
                let text = "code must be a non-empty string (KeyboardEvent.code)";
                return ready(Err(invalid(text)));
            }
        };
        let Some(down) = p.get("down").and_then(Value::as_bool) else {
            return ready(Err(invalid("down must be a boolean")));
        };
        let key = match resolve_key_code(&code) {
            Ok(k) => k,
            Err(e) => return ready(Err(plain(e))),
        };
        let tracked = client.clone();
        self.serialized(client, false, move |me| async move {
            me.track_key(tracked.as_ref(), &key, down);
            if me.dry.active() {
                let resolved = obj(vec![
                    ("code", ostr(&key.code)),
                    ("vk", onum(f64::from(key.vk))),
                    ("scan", onum(f64::from(key.scan))),
                    ("ext", OValue::Bool(key.ext)),
                    ("vkMode", OValue::Bool(key.vk_mode)),
                    ("up", OValue::Bool(!down)),
                ]);
                me.dry.record("input.keyraw", &p, &resolved);
                return Ok(Value::Bool(true));
            }
            let args = json!({"vk": key.vk, "scan": key.scan, "ext": key.ext,
                "vkMode": key.vk_mode, "up": !down});
            me.op("keyraw", args, OP_TIMEOUT).await?;
            Ok(Value::Bool(true))
        })
    }

    fn text(self: Arc<Self>, p: Value, client: Option<Client>) -> ReplyFuture {
        let Some(text) = p.get("text").and_then(Value::as_str).map(String::from) else {
            return ready(Err(invalid("text must be a string")));
        };
        let length = js_len(&text);
        if length > TEXT_MAX_CHARS {
            let msg = format!("text is too long (max {TEXT_MAX_CHARS} characters)");
            return ready(Err(invalid(&msg)));
        }
        self.serialized(client, false, move |me| async move {
            if me.dry.active() {
                let resolved = obj(vec![("text", ostr(&text)), ("length", onum(length as f64))]);
                me.dry.record("input.text", &p, &resolved);
                return Ok(Value::Bool(true));
            }
            if text.is_empty() {
                return Ok(Value::Bool(true));
            }
            let ms = 10_000 + 5 * u64::try_from(length).unwrap_or(u64::MAX / 8);
            let timeout = Duration::from_millis(ms);
            me.op("text", json!({ "text": text }), timeout).await?;
            Ok(Value::Bool(true))
        })
    }

    // ---- the queue -----------------------------------------------------------------------

    /// Runs `job` after every earlier input of `client` finished (whatever its outcome). Once
    /// the client closed, queued input is skipped (`false`) unless `always` (the release).
    fn serialized<F, Fut>(
        self: &Arc<Self>,
        client: Option<Client>,
        always: bool,
        job: F,
    ) -> ReplyFuture
    where
        F: FnOnce(Arc<Input>) -> Fut + Send + 'static,
        Fut: Future<Output = Reply> + Send + 'static,
    {
        let me = Arc::clone(self);
        let Some(client) = client else {
            return Box::pin(job(me));
        };
        let (prev, done) = {
            let mut st = lock(&self.state);
            let q = st.queues.entry(client.clone()).or_insert(Queue {
                tail: None,
                pending: 0,
            });
            let (tx, rx) = oneshot::channel();
            q.pending += 1;
            (q.tail.replace(rx), tx)
        };
        let turn = Turn {
            input: Arc::clone(&me),
            client,
            done: Some(done),
        };
        Box::pin(async move {
            if let Some(prev) = prev {
                let _ = prev.await;
            }
            let closed = lock(&me.state).closed.contains(&turn.client);
            if closed && !always {
                return Ok(Value::Bool(false));
            }
            let reply = job(Arc::clone(&me)).await;
            drop(turn);
            reply
        })
    }

    fn track_key(&self, client: Option<&Client>, key: &RawKey, down: bool) {
        let Some(client) = client else {
            return;
        };
        let mut st = lock(&self.state);
        if down {
            let h = st.held.entry(client.clone()).or_default();
            // Re-inserted: the release order is the reverse press order.
            h.keys.retain(|k| k.code != key.code);
            h.keys.push(key.clone());
        } else if let Some(h) = st.held.get_mut(client) {
            h.keys.retain(|k| k.code != key.code);
        }
    }

    fn track_button(&self, client: Option<&Client>, button: &'static str, action: &str) {
        let Some(client) = client else {
            return;
        };
        let mut st = lock(&self.state);
        if action == "down" {
            let h = st.held.entry(client.clone()).or_default();
            if !h.buttons.contains(&button) {
                h.buttons.push(button);
            }
        } else if action == "up" {
            if let Some(h) = st.held.get_mut(client) {
                h.buttons.retain(|b| *b != button);
            }
        }
    }

    /// Key-ups (reverse press order) and button-ups of everything `client` holds, without
    /// moving the pointer. `explicit`: `input.releaseAll` (recorded even when nothing is held).
    async fn release_held(
        &self,
        client: Option<&Client>,
        reason: &str,
        explicit: bool,
        params: Option<Value>,
    ) -> Reply {
        let held = client.and_then(|c| lock(&self.state).held.remove(c));
        let (mut keys, buttons) = held.map(|h| (h.keys, h.buttons)).unwrap_or_default();
        keys.reverse();
        if !explicit && keys.is_empty() && buttons.is_empty() {
            return Ok(Value::Bool(false));
        }
        if self.dry.active() {
            let codes = OValue::Arr(keys.iter().map(|k| ostr(&k.code)).collect());
            let pressed = OValue::Arr(buttons.iter().copied().map(ostr).collect());
            let why = ostr(reason);
            let resolved = obj(vec![("keys", codes), ("buttons", pressed), ("reason", why)]);
            let params = params.unwrap_or_else(|| json!({ "reason": reason }));
            self.dry.record("input.releaseAll", &params, &resolved);
            return Ok(Value::Bool(true));
        }
        if keys.is_empty() && buttons.is_empty() {
            return Ok(Value::Bool(true));
        }
        if !explicit {
            let id = client.map_or("?", |c| c.id.as_str());
            let (k, b) = (keys.len(), buttons.len());
            let text = format!("releasing {k} key(s) / {b} button(s) held by client {id}");
            self.log.info(&format!("{text} ({reason})"));
        }
        let keys: Vec<Value> = keys.iter().map(RawKey::release_arg).collect();
        let args = json!({"keys": keys, "buttons": buttons});
        self.op("release", args, OP_TIMEOUT).await?;
        Ok(Value::Bool(true))
    }

    /// Releases what `client` holds, queued behind its pending input (what it holds is looked
    /// at when its turn comes). Runs on its own; the receiver turns true when it is done.
    pub(crate) fn auto_release(
        &self,
        client: &Client,
        reason: &'static str,
    ) -> Option<watch::Receiver<bool>> {
        let me = self.me.upgrade()?;
        {
            let st = lock(&self.state);
            if !st.held.contains_key(client) && !st.queues.contains_key(client) {
                return None;
            }
        }
        let c = client.clone();
        let job = me.serialized(Some(client.clone()), true, move |me| async move {
            let holds = lock(&me.state).held.contains_key(&c);
            if !holds {
                return Ok(Value::Bool(false));
            }
            me.release_held(Some(&c), reason, false, None).await
        });
        let (tx, rx) = watch::channel(false);
        let id = {
            let mut st = lock(&self.state);
            st.next_release += 1;
            let id = st.next_release;
            st.releases.retain(|(_, done)| !*done.borrow());
            st.releases.push((id, rx.clone()));
            id
        };
        let log = self.log.clone();
        tokio::spawn(async move {
            if let Err(e) = job.await {
                let why = e.message;
                log.warn(&format!("could not release held input ({reason}): {why}"));
            }
            lock(&me.state).releases.retain(|(i, _)| *i != id);
            let _ = tx.send(true);
        });
        Some(rx)
    }

    /// The socket closed: its queued input is dropped and what it holds is released.
    pub(crate) fn on_client_closed(&self, client: &Client) {
        {
            let mut st = lock(&self.state);
            if st.queues.contains_key(client) {
                st.closed.insert(client.clone());
            }
        }
        let _ = self.auto_release(client, "client closed");
    }

    /// The clients of a Node link with input state (queued or held).
    pub(crate) fn clients_of(&self, link: u64) -> Vec<Client> {
        let st = lock(&self.state);
        let mut out: Vec<Client> = st.held.keys().filter(|c| c.link == link).cloned().collect();
        for c in st.queues.keys() {
            if c.link == link && !out.contains(c) {
                out.push(c.clone());
            }
        }
        out
    }

    /// Releases what every client holds; waits for the releases (2 s at most).
    pub(crate) async fn dispose(&self) {
        let clients: Vec<Client> = lock(&self.state).held.keys().cloned().collect();
        for c in &clients {
            let _ = self.auto_release(c, "dispose");
        }
        let pending: Vec<watch::Receiver<bool>> = {
            let st = lock(&self.state);
            st.releases.iter().map(|(_, rx)| rx.clone()).collect()
        };
        if pending.is_empty() {
            return;
        }
        let waits = pending.into_iter().map(|mut rx| async move {
            let _ = rx.wait_for(|done| *done).await;
        });
        let all = futures_util::future::join_all(waits);
        let _ = tokio::time::timeout(DISPOSE_WAIT, all).await;
    }

    /// What a client holds (tests): key codes in press order, buttons.
    #[cfg(test)]
    pub(crate) fn held_input(&self, client: &Client) -> (Vec<String>, Vec<&'static str>) {
        let st = lock(&self.state);
        match st.held.get(client) {
            Some(h) => {
                let keys: Vec<String> = h.keys.iter().map(|k| k.code.clone()).collect();
                (keys, h.buttons.clone())
            }
            None => (Vec::new(), Vec::new()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helper::{OpFuture, ScriptFn};

    type Lines = Arc<Mutex<Vec<String>>>;
    type Calls = Arc<Mutex<Vec<(String, Value)>>>;

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn logger() -> (Log, Lines) {
        let lines: Lines = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&lines);
        let sink = move |l: &str| seen.lock().unwrap().push(l.to_string());
        (Log::with_debug(Arc::new(sink), true), lines)
    }

    /// The scripted helper: two 1920×1080 monitors side by side; `text: "slow"` takes 200 ms,
    /// `text: "fail"` fails.
    fn script(calls: &Calls) -> ScriptFn {
        let seen = Arc::clone(calls);
        Arc::new(move |op: String, args: Value| -> OpFuture {
            seen.lock().unwrap().push((op.clone(), args.clone()));
            Box::pin(async move {
                if op == "monitors" {
                    return Ok(json!([
                        {"index": 0, "x": 0, "y": 0, "width": 1920, "height": 1080},
                        {"index": 1, "x": 1920, "y": 0, "width": 1920, "height": 1080}
                    ]));
                }
                if args.get("text") == Some(&json!("slow")) {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                if args.get("text") == Some(&json!("fail")) {
                    return Err("helper said no".to_string());
                }
                Ok(Value::Bool(true))
            })
        })
    }

    fn input(dry: bool) -> (Arc<Input>, Calls, Lines) {
        let (log, lines) = logger();
        let calls: Calls = Arc::new(Mutex::new(Vec::new()));
        let helper = Helper::scripted(script(&calls), log.clone());
        let dry_run = Arc::new(DryRun::new(&log));
        dry_run.force(dry);
        (Input::new(helper, dry_run, &log), calls, lines)
    }

    fn c1() -> Client {
        Client {
            link: 1,
            id: "c1".to_string(),
        }
    }

    fn call(i: &Arc<Input>, m: &str, p: Value) -> ReplyFuture {
        i.dispatch(m, p, Some(c1())).unwrap()
    }

    /// The helper ops so far, `monitors` left out.
    fn ops(calls: &Calls) -> Vec<String> {
        let calls = calls.lock().unwrap();
        let ops = calls.iter().map(|(op, _)| op.clone());
        ops.filter(|o| o != "monitors").collect()
    }

    fn sent(calls: &Calls, op: &str) -> Vec<Value> {
        let calls = calls.lock().unwrap();
        let found = calls.iter().filter(|(o, _)| o == op);
        found.map(|(_, args)| args.clone()).collect()
    }

    #[test]
    fn validation_texts() {
        let (i, calls, _) = input(false);
        let rt = rt();
        let check = |m: &str, p: Value, want: &str| {
            let e = rt.block_on(call(&i, m, p.clone())).unwrap_err();
            assert_eq!(e.message, want, "{m} {p}");
        };
        let zero = json!({"x": 0, "y": 0});
        let with = |k: &str, v: Value| {
            let mut p = zero.clone();
            p[k] = v;
            p
        };
        let want = "invalid params: y must be a number (0..1)";
        check("input.mouse", json!({"x": 0.5}), want);
        let want = "invalid params: x must be a number (0..1)";
        check("input.mouse", json!({"x": "1", "y": 0}), want);
        let want = "invalid params: monitor must be between -1 and 64";
        check("input.mouse", with("monitor", json!(65)), want);
        let want = "invalid params: action is required (move|click|dblclick|down|up|scroll)";
        check("input.mouse", zero.clone(), want);
        let scroll = with("action", json!("scroll"));
        let want = "invalid params: delta must be a number for scroll (or deltaX)";
        check("input.mouse", scroll.clone(), want);
        let mut p = scroll.clone();
        p["delta"] = json!("1");
        let want = "invalid params: delta must be a number for scroll";
        check("input.mouse", p, want);
        let mut p = scroll;
        p["deltaX"] = json!(true);
        check("input.mouse", p, "invalid params: deltaX must be a number");
        let want = "invalid params: key must be a non-empty string";
        check("input.key", json!({}), want);
        let want = "invalid params: code must be a non-empty string (KeyboardEvent.code)";
        check("input.keyraw", json!({"code": ""}), want);
        let want = "invalid params: down must be a boolean";
        check("input.keyraw", json!({"code": "KeyA"}), want);
        let p = json!({"code": "Nope", "down": true});
        check("input.keyraw", p, "unknown key code: Nope");
        let want = "invalid params: text must be a string";
        check("input.text", json!({"text": 1}), want);
        let long = json!({"text": "x".repeat(20_001)});
        let want = "invalid params: text is too long (max 20000 characters)";
        check("input.text", long, want);
        assert!(ops(&calls).is_empty());
        assert!(i.dispatch("input.nope", json!({}), None).is_none());
    }

    #[test]
    fn one_clients_input_runs_in_order() {
        let (i, calls, _) = input(false);
        rt().block_on(async {
            // Reserved in arrival order: the slow text first, the key after it.
            let a = call(&i, "input.text", json!({"text": "slow"}));
            let b = call(&i, "input.key", json!({"key": "a", "mods": ["ctrl"]}));
            let other = i.dispatch("input.key", json!({"key": "b"}), None).unwrap();
            let (b, a, other) = tokio::join!(b, a, other);
            assert_eq!(a.unwrap(), true);
            assert_eq!(b.unwrap(), true);
            assert_eq!(other.unwrap(), true);
            // The untracked call did not wait for c1's queue; c1's key waited for its text.
            assert_eq!(ops(&calls), ["text", "key", "key"]);
            let keys = sent(&calls, "key");
            assert_eq!(keys[0], json!({"vk": 0x42, "mods": []}));
            assert_eq!(keys[1], json!({"vk": 0x41, "mods": [0x11]}));
            let e = call(&i, "input.text", json!({"text": "fail"})).await;
            assert_eq!(e.unwrap_err().message, "helper said no");
            let empty = call(&i, "input.text", json!({"text": ""})).await;
            assert_eq!(empty.unwrap(), true, "an empty text is not sent");
        });
        assert_eq!(ops(&calls).len(), 4);
        let drained = lock(&i.state).queues.is_empty();
        assert!(drained, "the queue is gone once drained");
    }

    #[test]
    fn mouse_pixels_and_held_buttons() {
        let (i, calls, _) = input(false);
        rt().block_on(async {
            let p = json!({"x": 1.0, "y": 0.5, "monitor": 1, "action": "down", "button": "right"});
            assert_eq!(call(&i, "input.mouse", p).await.unwrap(), true);
            let want = json!({"x": 3839, "y": 540, "action": "down", "button": "right",
                "delta": 0, "deltaX": 0});
            assert_eq!(sent(&calls, "mouse")[0], want);
            assert_eq!(i.held_input(&c1()).1, ["right"]);
            let p = json!({"x": 0, "y": 0, "monitor": -1, "action": "scroll", "delta": 500});
            assert_eq!(call(&i, "input.mouse", p).await.unwrap(), true);
            assert_eq!(sent(&calls, "mouse")[1]["delta"], 100);
            let p = json!({"x": 0, "y": 0, "monitor": 5, "action": "move"});
            let e = call(&i, "input.mouse", p).await.unwrap_err();
            assert_eq!(e.message, "no such monitor: 5 (have 2)");
        });
    }

    #[test]
    fn held_keys_are_released_in_reverse_order_on_close() {
        let (i, calls, lines) = input(false);
        rt().block_on(async {
            let presses = [
                ("ShiftLeft", true),
                ("KeyA", true),
                ("ControlLeft", true),
                ("KeyA", false),
                ("ShiftLeft", true),
            ];
            for (code, down) in presses {
                let p = json!({"code": code, "down": down});
                assert_eq!(call(&i, "input.keyraw", p).await.unwrap(), true);
            }
            assert_eq!(i.held_input(&c1()).0, ["ControlLeft", "ShiftLeft"]);
            let p = json!({"x": 0, "y": 0, "action": "down"});
            assert_eq!(call(&i, "input.mouse", p).await.unwrap(), true);
            // Input still queued when the socket closes is dropped; the release still runs.
            let late = call(&i, "input.text", json!({"text": "slow"}));
            let dropped = call(&i, "input.keyraw", json!({"code": "KeyB", "down": true}));
            i.on_client_closed(&c1());
            let (late, dropped) = tokio::join!(late, dropped);
            assert_eq!(late.unwrap(), false, "queued before the close: skipped");
            assert_eq!(dropped.unwrap(), false);
            for _ in 0..200 {
                if lock(&i.state).releases.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(lock(&i.state).releases.is_empty(), "the release finished");
        });
        let release = sent(&calls, "release");
        assert_eq!(release.len(), 1);
        // ShiftLeft / ControlLeft: VK_LSHIFT 0xa0, VK_LCONTROL 0xa2 (screen.js:102-106, keys.json).
        let shift = json!({"vk": 0xa0, "scan": 0x2a, "ext": false, "vkMode": false});
        let ctrl = json!({"vk": 0xa2, "scan": 0x1d, "ext": false, "vkMode": false});
        let want = json!([shift, ctrl]);
        assert_eq!(release[0]["keys"], want, "reverse press order");
        assert_eq!(release[0]["buttons"], json!(["left"]));
        let raw = sent(&calls, "keyraw");
        assert!(!raw.iter().any(|a| a["vk"] == 0x42), "KeyB never ran");
        assert!(sent(&calls, "text").is_empty(), "the slow text never ran");
        let lines = lines.lock().unwrap().clone();
        let want = "[screen] releasing 2 key(s) / 1 button(s) held by client c1 (client closed)";
        assert!(lines.iter().any(|l| l.ends_with(want)), "{lines:?}");
        assert!(i.held_input(&c1()).0.is_empty());
        let st = lock(&i.state);
        assert!(st.closed.is_empty(), "the close mark goes with the queue");
        assert!(st.queues.is_empty());
    }

    #[test]
    fn dry_run_lines() {
        let (i, calls, lines) = input(true);
        rt().block_on(async {
            let p = json!({"x": 0.25, "y": 1, "action": "click"});
            assert_eq!(call(&i, "input.mouse", p).await.unwrap(), true);
            let p = json!({"key": "A", "mods": ["alt"]});
            assert_eq!(call(&i, "input.key", p).await.unwrap(), true);
            let p = json!({"code": "NumpadEnter", "down": true});
            assert_eq!(call(&i, "input.keyraw", p).await.unwrap(), true);
            let p = json!({"text": "h\u{e9}"});
            assert_eq!(call(&i, "input.text", p).await.unwrap(), true);
            assert_eq!(call(&i, "input.releaseAll", json!({})).await.unwrap(), true);
            let p = json!({"x": 1});
            assert_eq!(call(&i, "input.releaseAll", p).await.unwrap(), true);
        });
        assert!(ops(&calls).is_empty(), "nothing injected");
        let lines = lines.lock().unwrap().clone();
        let has = |want: &str| lines.iter().any(|l| l.ends_with(want));
        let mouse = "{\"monitor\":0,\"x\":480,\"y\":1079,\"action\":\"click\",\
            \"button\":\"left\",\"delta\":0,\"deltaX\":0}";
        assert!(has(&format!("[dryrun] input.mouse {mouse}")), "{lines:?}");
        assert!(has("[dryrun] input.key {\"vk\":65,\"mods\":[18,16]}"));
        let raw = "{\"code\":\"NumpadEnter\",\"vk\":13,\"scan\":28,\"ext\":true,\
            \"vkMode\":false,\"up\":false}";
        assert!(has(&format!("[dryrun] input.keyraw {raw}")));
        let text = "[dryrun] input.text {\"text\":\"h\u{e9}\",\"length\":2}";
        assert!(has(text));
        let release = "{\"keys\":[\"NumpadEnter\"],\"buttons\":[],\"reason\":\"input.releaseAll\"}";
        assert!(has(&format!("[dryrun] input.releaseAll {release}")));
        let entries = i.dry.entries();
        let last = entries.last().unwrap();
        assert_eq!(last["params"], json!({"x": 1}));
        let keys = last["resolved"]["keys"].clone();
        assert_eq!(keys, json!([]), "recorded when nothing is held");
    }
}
