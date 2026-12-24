//! Screen streaming (m67 §5.4, normative; screen.js:289-612, 718-898): `screen.monitors`,
//! `screen.start`, `screen.ack`, `screen.stop`, `screen.snapshot`.
//!
//! Per client stream, every 1/fps s (deadline-based): skip while two frames are un-acked or the
//! socket is backed up (`client.buffered`, M6), polling only the pointer then; else grab the
//! monitor through the helper (captures shared by streams with the same settings) and send
//! `screen.meta` + the binary frame `[0x01][u32 BE seq][u16 BE monitor][jpeg]` when the image
//! changed or nothing was sent for 5 s, or a cursor-only `screen.meta` (same seq) when only the
//! pointer moved. The pointer is never drawn into a streamed image.

use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use bytes::Bytes;
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch, Notify};

use crate::door::{DoorError, Reply, ReplyFuture};
use crate::helper::{Helper, Hook};
use crate::input::{monitor_param, ready, Client, Input};
use crate::jsonfile;
use crate::log::Log;
use crate::params::{
    clamp, invalid, js_integer, js_round, js_to_number, num, opt_number, params_object, plain,
    truthy,
};
use crate::util::lock;

pub(crate) const FRAME_TYPE_SCREEN: u8 = 0x01;
pub(crate) const FRAME_HEADER_BYTES: usize = 7;
const MAX_IN_FLIGHT: usize = 2;
/// An un-acked frame older than this is taken as lost.
const ACK_TIMEOUT: Duration = Duration::from_secs(10);
const KEEP_ALIVE: Duration = Duration::from_secs(5);
const GRAB_TIMEOUT: Duration = Duration::from_secs(10);
const CURSOR_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_ERROR_BACKOFF_MS: f64 = 5000.0;
const FPS: (f64, f64) = (0.2, 15.0);
const QUALITY: (f64, f64) = (10.0, 90.0);
const MAX_WIDTH: (f64, f64) = (320.0, 3840.0);
const DISPOSED: &str = "screen module disposed";

/// The methods this module answers.
pub(crate) const METHODS: &[&str] = &[
    "screen.monitors",
    "screen.start",
    "screen.ack",
    "screen.stop",
    "screen.snapshot",
];

/// `[0x01][u32 BE seq][u16 BE monitor (-1 → 0xFFFF)][jpeg]`.
pub(crate) fn encode_frame(seq: u32, monitor: i64, jpeg: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(FRAME_HEADER_BYTES + jpeg.len());
    out.push(FRAME_TYPE_SCREEN);
    out.extend_from_slice(&seq.to_be_bytes());
    let index = (monitor & 0xffff) as u16;
    out.extend_from_slice(&index.to_be_bytes());
    out.extend_from_slice(jpeg);
    out
}

/// The seq after `seq` (wraps 0xFFFFFFFF → 1; 0 means "nothing sent yet").
pub(crate) fn next_seq(seq: u32) -> u32 {
    if seq == u32::MAX {
        1
    } else {
        seq + 1
    }
}

/// A stream's settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Settings {
    pub(crate) fps: f64,
    pub(crate) quality: i64,
    pub(crate) max_width: i64,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            fps: 2.0,
            quality: 50,
            max_width: 1280,
        }
    }
}

/// `config.json` `screen` `{fps, quality, maxWidth}`: each `Number()`-converted, clamped, and
/// rounded (quality, maxWidth); anything not finite keeps the built-in default.
pub(crate) fn screen_defaults(config: &Value) -> Settings {
    let builtin = Settings::default();
    let s = config.get("screen");
    let pick = |key: &str, (lo, hi): (f64, f64), def: f64| {
        let v = js_to_number(s.and_then(|s| s.get(key)));
        if v.is_finite() {
            clamp(v, lo, hi)
        } else {
            def
        }
    };
    Settings {
        fps: pick("fps", FPS, builtin.fps),
        quality: js_round(pick("quality", QUALITY, builtin.quality as f64)) as i64,
        max_width: js_round(pick("maxWidth", MAX_WIDTH, builtin.max_width as f64)) as i64,
    }
}

/// `fps`, `quality`, `maxWidth` of a call over `base`.
fn stream_settings(p: &Value, base: Settings) -> Result<Settings, DoorError> {
    let (lo, hi) = FPS;
    let fps = opt_number(p, "fps", base.fps, lo, hi)?;
    let (lo, hi) = QUALITY;
    let quality = js_round(opt_number(p, "quality", base.quality as f64, lo, hi)?) as i64;
    let (lo, hi) = MAX_WIDTH;
    let max_width = js_round(opt_number(p, "maxWidth", base.max_width as f64, lo, hi)?) as i64;
    Ok(Settings {
        fps,
        quality,
        max_width,
    })
}

/// The helper's `pointer` as the protocol's `cursor`: `{x, y}` clamped to 0..1 and `visible`,
/// or null.
fn normalize_cursor(p: Option<&Value>) -> Value {
    let Some(p) = p.filter(|p| p.is_object()) else {
        return Value::Null;
    };
    let finite = |k: &str| p.get(k).and_then(Value::as_f64).filter(|n| n.is_finite());
    let (Some(x), Some(y)) = (finite("x"), finite("y")) else {
        return Value::Null;
    };
    let visible = p.get("visible") != Some(&Value::Bool(false));
    json!({"x": num(clamp(x, 0.0, 1.0)), "y": num(clamp(y, 0.0, 1.0)), "visible": visible})
}

fn cursor_key(cursor: &Value) -> String {
    let n = |k: &str| jsonfile::js_number(cursor.get(k).and_then(Value::as_f64).unwrap_or(0.0));
    if cursor.is_object() {
        let visible = u8::from(cursor.get("visible") == Some(&Value::Bool(true)));
        format!("{},{},{visible}", n("x"), n("y"))
    } else {
        "null".to_string()
    }
}

fn millis(ms: f64) -> Duration {
    Duration::from_secs_f64(ms.max(0.0) / 1000.0)
}

/// Milliseconds from now until `at` (negative when it passed).
fn until_ms(at: Instant) -> f64 {
    let now = Instant::now();
    if at >= now {
        (at - now).as_secs_f64() * 1000.0
    } else {
        -((now - at).as_secs_f64() * 1000.0)
    }
}

/// Sends a `screen.meta` (`p`) and, when given, the binary frame right after it, to one client;
/// false when the client cannot be reached any more.
pub(crate) type FrameSink = Arc<dyn Fn(&Client, &Value, Option<&[u8]>) -> bool + Send + Sync>;
/// The client's socket is backed up (its last `client.buffered` said `high`).
pub(crate) type BackedUp = Arc<dyn Fn(&Client) -> bool + Send + Sync>;

/// One grab, shared by the streams with the same settings.
#[derive(Debug, Clone)]
struct Frame {
    hash: String,
    data: Bytes,
    width: Value,
    height: Value,
    cursor: Value,
    /// When its grab started (the pixels' age).
    at: Instant,
}

type CaptureResult = Option<Result<Frame, String>>;

#[derive(Default)]
struct Capture {
    frame: Option<Frame>,
    inflight: Option<watch::Receiver<CaptureResult>>,
}

/// A parsed grab answer.
struct Grabbed {
    hash: String,
    data: Option<Bytes>,
    width: Value,
    height: Value,
    cursor: Value,
}

fn parse_grab(r: &Value) -> Result<Grabbed, String> {
    let Some(hash) = r.get("hash").and_then(Value::as_str) else {
        return Err("bad grab result".to_string());
    };
    let data = if truthy(r.get("unchanged")) {
        None
    } else {
        let text = r.get("data").and_then(Value::as_str).unwrap_or_default();
        let decoded = STANDARD.decode(text).ok().filter(|d| !d.is_empty());
        let Some(bytes) = decoded else {
            return Err("grab returned no image data".to_string());
        };
        Some(Bytes::from(bytes))
    };
    Ok(Grabbed {
        hash: hash.to_string(),
        data,
        width: r.get("width").cloned().unwrap_or(Value::Null),
        height: r.get("height").cloned().unwrap_or(Value::Null),
        cursor: normalize_cursor(r.get("pointer")),
    })
}

fn capture_key(monitor: i64, s: Settings) -> String {
    format!("{monitor}|{}|{}", s.max_width, s.quality)
}

/// What goes to a client, in order: a `screen.meta`, with its frame or alone.
struct Emit {
    client: Client,
    meta: Value,
    frame: Option<Vec<u8>>,
}

struct Stream {
    id: u64,
    monitor: i64,
    settings: Settings,
    seq: u32,
    /// seq → sent at, in send order.
    in_flight: Vec<(u32, Instant)>,
    last_hash: Option<String>,
    last_sent_at: Option<Instant>,
    last_width: Value,
    last_height: Value,
    last_cursor_key: Option<String>,
    /// A frame for the current settings is on the client.
    frame_current: bool,
    cursor_polling: bool,
    next_at: Option<Instant>,
    /// The next tick.
    due: Option<Instant>,
    wake: Arc<Notify>,
    busy: bool,
    blocked: bool,
    error_streak: u32,
}

impl Stream {
    fn new(id: u64, monitor: i64, settings: Settings) -> Stream {
        Stream {
            id,
            monitor,
            settings,
            seq: 0,
            in_flight: Vec::new(),
            last_hash: None,
            last_sent_at: None,
            last_width: Value::Null,
            last_height: Value::Null,
            last_cursor_key: None,
            frame_current: false,
            cursor_polling: false,
            next_at: None,
            due: None,
            wake: Arc::new(Notify::new()),
            busy: false,
            blocked: false,
            error_streak: 0,
        }
    }

    fn interval_ms(&self) -> f64 {
        1000.0 / self.settings.fps
    }

    fn key(&self) -> String {
        capture_key(self.monitor, self.settings)
    }

    fn schedule(&mut self, delay_ms: f64) {
        let ms = js_round(delay_ms.max(0.0));
        self.due = Some(Instant::now() + millis(ms));
        self.wake.notify_one();
    }

    /// The frame as `screen.meta` + binary (the state moves on as if it was sent).
    fn send_frame(&mut self, client: &Client, frame: &Frame) -> Emit {
        let seq = next_seq(self.seq);
        let meta = json!({"seq": seq, "monitor": self.monitor, "width": frame.width,
            "height": frame.height, "cursor": frame.cursor});
        self.last_cursor_key = Some(cursor_key(&frame.cursor));
        self.seq = seq;
        let now = Instant::now();
        self.in_flight.retain(|(s, _)| *s != seq);
        self.in_flight.push((seq, now));
        self.last_hash = Some(frame.hash.clone());
        self.last_sent_at = Some(now);
        self.last_width = frame.width.clone();
        self.last_height = frame.height.clone();
        self.frame_current = true;
        Emit {
            client: client.clone(),
            meta,
            frame: Some(encode_frame(seq, self.monitor, &frame.data)),
        }
    }

    /// A cursor-only `screen.meta` for the frame the client shows, when the pointer moved.
    fn maybe_cursor(&mut self, client: &Client, cursor: Value) -> Option<Emit> {
        if self.seq == 0 || !self.frame_current {
            return None;
        }
        let key = cursor_key(&cursor);
        if self.last_cursor_key.as_deref() == Some(key.as_str()) {
            return None;
        }
        self.last_cursor_key = Some(key);
        let meta = json!({"seq": self.seq, "monitor": self.monitor, "width": self.last_width,
            "height": self.last_height, "cursor": cursor});
        Some(Emit {
            client: client.clone(),
            meta,
            frame: None,
        })
    }
}

#[derive(Default)]
struct State {
    disposed: bool,
    streams: HashMap<Client, Stream>,
    captures: HashMap<String, Capture>,
    /// Bumped by every stop and close: a `screen.start` still resolving its monitor sees it.
    stop_gens: HashMap<Client, u64>,
    next_id: u64,
}

impl State {
    /// Drops the captures no stream uses any more (except those in flight).
    fn prune(&mut self) {
        let live: Vec<String> = self.streams.values().map(Stream::key).collect();
        self.captures
            .retain(|key, c| c.inflight.is_some() || live.iter().any(|k| k == key));
    }
}

/// What a tick does after its first look at the stream.
enum Plan {
    Done,
    Blocked {
        poll: bool,
        monitor: i64,
    },
    Capture {
        key: String,
        monitor: i64,
        settings: Settings,
        max_age_ms: f64,
        seen: Option<String>,
    },
}

/// The screen streams.
pub(crate) struct Screen {
    me: Weak<Screen>,
    helper: Arc<Helper>,
    input: Arc<Input>,
    log: Log,
    defaults: Settings,
    keep_alive: Duration,
    backed_up: BackedUp,
    state: Mutex<State>,
    /// Emissions in the order they were decided (sent by one task, never under a lock).
    emits: mpsc::UnboundedSender<Emit>,
    hook: Mutex<Option<Hook>>,
}

impl Screen {
    /// Call inside the door runtime (it starts the sending task).
    pub(crate) fn new(
        helper: Arc<Helper>,
        input: Arc<Input>,
        log: &Log,
        defaults: Settings,
        sink: FrameSink,
        backed_up: BackedUp,
    ) -> Arc<Screen> {
        Screen::build(helper, input, log, defaults, (sink, backed_up), KEEP_ALIVE)
    }

    fn build(
        helper: Arc<Helper>,
        input: Arc<Input>,
        log: &Log,
        defaults: Settings,
        (sink, backed_up): (FrameSink, BackedUp),
        keep_alive: Duration,
    ) -> Arc<Screen> {
        let (tx, rx) = mpsc::unbounded_channel();
        let screen = Arc::new_cyclic(|me| Screen {
            me: me.clone(),
            helper,
            input,
            log: log.scope("screen"),
            defaults,
            keep_alive,
            backed_up,
            state: Mutex::new(State::default()),
            emits: tx,
            hook: Mutex::new(None),
        });
        tokio::spawn(send_loop(Arc::downgrade(&screen), sink, rx));
        screen
    }

    /// Called (never with a lock held) when `status()` or `streaming()` may have changed.
    pub(crate) fn set_hook(&self, hook: Option<Hook>) {
        *lock(&self.hook) = hook;
    }

    fn changed(&self) {
        let hook = lock(&self.hook).clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// `{screen: {streams}}`.
    pub(crate) fn status(&self) -> Value {
        let n = lock(&self.state).streams.len();
        json!({"screen": {"streams": n}})
    }

    /// The ids of a Node link's clients that stream (sorted).
    pub(crate) fn streaming(&self, link: u64) -> Vec<String> {
        let st = lock(&self.state);
        let mut ids: Vec<String> = st
            .streams
            .keys()
            .filter(|c| c.link == link)
            .map(|c| c.id.clone())
            .collect();
        ids.sort();
        ids
    }

    /// The clients of a Node link with a stream.
    pub(crate) fn clients_of(&self, link: u64) -> Vec<Client> {
        let mut out: Vec<Client> = lock(&self.state).streams.keys().cloned().collect();
        out.retain(|c| c.link == link);
        out
    }

    /// One screen method (`None`: not one). Stops and acks take effect now, in arrival order.
    pub(crate) fn dispatch(
        &self,
        m: &str,
        p: Value,
        client: Option<Client>,
    ) -> Option<ReplyFuture> {
        let me = self.me.upgrade()?;
        let p = params_object(p);
        let fut: ReplyFuture = match m {
            "screen.monitors" => Box::pin(async move {
                let list = me.input.monitors.get(true).await.map_err(plain)?;
                Ok(Value::Array(list))
            }),
            "screen.start" => me.start(p, client),
            "screen.ack" => ready(me.ack(&p, client.as_ref())),
            "screen.stop" => me.stop(client),
            "screen.snapshot" => Box::pin(async move { me.snapshot(p).await }),
            _ => return None,
        };
        Some(fut)
    }

    fn start(self: Arc<Self>, p: Value, client: Option<Client>) -> ReplyFuture {
        let disposed = lock(&self.state).disposed;
        if disposed {
            return ready(Err(plain(DISPOSED)));
        }
        let Some(client) = client else {
            return ready(Err(plain("screen.start requires a client socket")));
        };
        let (previous, gen) = {
            let st = lock(&self.state);
            let previous = st.streams.get(&client).map(|s| (s.monitor, s.settings));
            (previous, st.stop_gens.get(&client).copied().unwrap_or(0))
        };
        let checked = monitor_param(&p, previous.map_or(0, |(m, _)| m)).and_then(|monitor| {
            let base = previous.map_or(self.defaults, |(_, s)| s);
            Ok((monitor, stream_settings(&p, base)?))
        });
        let (monitor, settings) = match checked {
            Ok(v) => v,
            Err(e) => return ready(Err(e)),
        };
        Box::pin(async move {
            let info = self.input.monitors.resolve(monitor).await.map_err(plain)?;
            self.begin(client, gen, monitor, settings, info)
        })
    }

    /// The rest of `screen.start` once the monitor is known.
    fn begin(&self, client: Client, gen: u64, monitor: i64, s: Settings, info: Value) -> Reply {
        let (created, result) = {
            let mut st = lock(&self.state);
            if st.disposed {
                return Err(plain(DISPOSED));
            }
            if st.stop_gens.get(&client).copied().unwrap_or(0) != gen {
                drop(st);
                let why = "cancelled by a stop during monitor lookup";
                let text = format!("screen.start for client {} {why}", client.id);
                self.log.debug(&text);
                let mut r = start_result(&info, s);
                r["stopped"] = Value::Bool(true);
                return Ok(r);
            }
            let id = st.next_id + 1;
            let (created, result) = match st.streams.entry(client.clone()) {
                Entry::Occupied(o) => {
                    // Updated in place; a fresh frame (and meta) for the new settings.
                    let stream = o.into_mut();
                    stream.settings = s;
                    stream.monitor = monitor;
                    stream.last_hash = None;
                    stream.last_cursor_key = None;
                    stream.next_at = None;
                    stream.frame_current = false;
                    if !stream.busy {
                        stream.schedule(0.0);
                    }
                    (false, start_result(&info, stream.settings))
                }
                Entry::Vacant(v) => {
                    let stream = v.insert(Stream::new(id, monitor, s));
                    stream.schedule(0.0);
                    (true, start_result(&info, stream.settings))
                }
            };
            if created {
                st.next_id = id;
            } else {
                st.prune();
            }
            (created.then_some(id), result)
        };
        if let Some(id) = created {
            if let Some(me) = self.me.upgrade() {
                tokio::spawn(run_stream(me, client.clone(), id));
            }
            let text = format!("stream started for client {}", client.id);
            self.log.debug(&text);
            self.changed();
        }
        Ok(result)
    }

    fn ack(&self, p: &Value, client: Option<&Client>) -> Reply {
        let Some(seq) = js_integer(p.get("seq")).filter(|n| *n >= 0.0) else {
            return Err(invalid("seq must be a non-negative integer"));
        };
        let Some(client) = client else {
            return Ok(Value::Bool(true));
        };
        let mut st = lock(&self.state);
        let Some(s) = st.streams.get_mut(client) else {
            return Ok(Value::Bool(true));
        };
        // Cumulative: acking N also releases every earlier frame.
        s.in_flight.retain(|(n, _)| f64::from(*n) > seq);
        if s.blocked && !s.busy && s.in_flight.len() < MAX_IN_FLIGHT {
            s.blocked = false;
            let due = match s.last_sent_at {
                Some(t) => s.interval_ms() - t.elapsed().as_secs_f64() * 1000.0,
                None => 0.0,
            };
            s.schedule(due.max(0.0));
        }
        Ok(Value::Bool(true))
    }

    fn stop(self: Arc<Self>, client: Option<Client>) -> ReplyFuture {
        let Some(client) = client else {
            return ready(Ok(Value::Bool(true)));
        };
        self.stop_stream(&client, "screen.stop");
        // Stopping the stream releases the keys and buttons the client holds.
        let release = self.input.auto_release(&client, "screen.stop");
        Box::pin(async move {
            if let Some(mut done) = release {
                let _ = done.wait_for(|d| *d).await;
            }
            Ok(Value::Bool(true))
        })
    }

    /// One frame with the pointer drawn in.
    async fn snapshot(&self, p: Value) -> Reply {
        let monitor = monitor_param(&p, 0)?;
        let (lo, hi) = QUALITY;
        let def = self.defaults.quality as f64;
        let quality = js_round(opt_number(&p, "quality", def, lo, hi)?);
        let (lo, hi) = MAX_WIDTH;
        let def = self.defaults.max_width as f64;
        let max_width = js_round(opt_number(&p, "maxWidth", def, lo, hi)?);
        self.input.monitors.resolve(monitor).await.map_err(plain)?;
        let args = json!({"monitor": monitor, "maxWidth": num(max_width), "quality": num(quality)});
        let r = self.helper.call("grab", args, GRAB_TIMEOUT).await;
        let r = r.map_err(plain)?;
        let Some(data) = r.get("data").and_then(Value::as_str) else {
            return Err(plain("capture failed"));
        };
        let field = |k: &str| r.get(k).cloned().unwrap_or(Value::Null);
        let (width, height) = (field("width"), field("height"));
        Ok(json!({"mime": "image/jpeg", "data": data, "width": width, "height": height}))
    }

    /// Stops a client's stream (and cancels a `screen.start` resolving its monitor).
    fn stop_stream(&self, client: &Client, reason: &str) -> bool {
        let removed = {
            let mut st = lock(&self.state);
            *st.stop_gens.entry(client.clone()).or_insert(0) += 1;
            let removed = st.streams.remove(client);
            if removed.is_some() {
                st.prune();
            }
            removed
        };
        let Some(stream) = removed else {
            return false;
        };
        stream.wake.notify_one();
        let id = &client.id;
        let text = format!("stream stopped for client {id} ({reason})");
        self.log.debug(&text);
        self.changed();
        true
    }

    /// The socket closed: its stream stops, its queued input is dropped and what it holds is
    /// released.
    pub(crate) fn on_client_closed(&self, client: &Client) {
        self.stop_stream(client, "client closed");
        self.input.on_client_closed(client);
    }

    /// A Node link ended: its clients are closed, then forgotten.
    pub(crate) fn forget_link(&self, link: u64) {
        let mut clients = self.clients_of(link);
        for c in self.input.clients_of(link) {
            if !clients.contains(&c) {
                clients.push(c);
            }
        }
        for c in &clients {
            self.on_client_closed(c);
        }
        lock(&self.state).stop_gens.retain(|c, _| c.link != link);
    }

    /// Stops every stream (the held input is released by [`Input::dispose`]).
    pub(crate) fn dispose(&self) {
        let stopped: Vec<(Client, Stream)> = {
            let mut st = lock(&self.state);
            st.disposed = true;
            st.captures.clear();
            st.streams.drain().collect()
        };
        for (client, stream) in &stopped {
            stream.wake.notify_one();
            let text = format!("stream stopped for client {} (dispose)", client.id);
            self.log.debug(&text);
        }
        if !stopped.is_empty() {
            self.changed();
        }
    }

    // ---- ticks ---------------------------------------------------------------------------

    async fn tick(&self, client: &Client, id: u64) {
        // Asked before the screen lock (lock order: screen before clients).
        let backed_up = (self.backed_up)(client);
        let plan = {
            let mut st = lock(&self.state);
            let disposed = st.disposed;
            match st.streams.get_mut(client) {
                Some(s) if s.id == id && !disposed && !s.busy => first_look(s, backed_up),
                _ => Plan::Done,
            }
        };
        match plan {
            Plan::Done => {}
            Plan::Blocked { poll, monitor } => {
                if poll {
                    if let Some(me) = self.me.upgrade() {
                        tokio::spawn(poll_cursor(me, client.clone(), id, monitor));
                    }
                }
            }
            Plan::Capture {
                key,
                monitor,
                settings,
                max_age_ms: age,
                seen,
            } => {
                let result = self.capture(&key, monitor, settings, age, seen).await;
                self.after_capture(client, id, &key, result);
            }
        }
    }

    fn after_capture(&self, client: &Client, id: u64, key: &str, result: Result<Frame, String>) {
        let mut note: Option<(bool, String)> = None;
        {
            let mut st = lock(&self.state);
            let disposed = st.disposed;
            let Some(s) = st.streams.get_mut(client).filter(|s| s.id == id) else {
                return;
            };
            s.busy = false;
            if disposed {
                return;
            }
            let interval = s.interval_ms();
            let mut immediate = false;
            let delay = match result {
                Ok(frame) => {
                    let mut delay = 0.0;
                    if key != s.key() {
                        // screen.start changed the settings meanwhile: grab again right away.
                        immediate = true;
                    } else {
                        let keep_alive = self.keep_alive;
                        let long_ago = s.last_sent_at.is_none_or(|t| t.elapsed() >= keep_alive);
                        let changed = s.last_hash.as_deref() != Some(frame.hash.as_str());
                        let emit = if changed || long_ago {
                            Some(s.send_frame(client, &frame))
                        } else {
                            s.maybe_cursor(client, frame.cursor.clone())
                        };
                        if let Some(emit) = emit {
                            let _ = self.emits.send(emit);
                        }
                        delay = s.next_at.map_or(0.0, until_ms);
                    }
                    if s.error_streak > 0 {
                        let n = s.error_streak;
                        note = Some((false, format!("capture recovered after {n} error(s)")));
                    }
                    s.error_streak = 0;
                    delay
                }
                Err(e) => {
                    // Typically the secure desktop (UAC prompt, lock screen): keep retrying.
                    s.error_streak += 1;
                    let n = s.error_streak;
                    if n == 1 || n % 30 == 0 {
                        note = Some((true, format!("capture failed ({n}x): {e}")));
                    }
                    s.next_at = None;
                    let exp = i32::try_from(n.min(6)).unwrap_or(6);
                    (interval * 2f64.powi(exp)).min(MAX_ERROR_BACKOFF_MS)
                }
            };
            s.schedule(if immediate { 0.0 } else { delay.max(5.0) });
        }
        match note {
            Some((true, text)) => self.log.warn(&text),
            Some((false, text)) => self.log.info(&text),
            None => {}
        }
    }

    /// A frame for these settings: a capture that started at most `max_age_ms` ago (unless the
    /// caller already has it), the one in flight, or a new grab.
    async fn capture(
        &self,
        key: &str,
        monitor: i64,
        settings: Settings,
        max_age_ms: f64,
        seen: Option<String>,
    ) -> Result<Frame, String> {
        let mut rx = {
            let mut st = lock(&self.state);
            let entry = st.captures.entry(key.to_string()).or_default();
            if let Some(rx) = entry.inflight.clone() {
                rx
            } else {
                if let Some(f) = &entry.frame {
                    let fresh = f.at.elapsed().as_secs_f64() * 1000.0 <= max_age_ms;
                    if fresh && seen.as_deref() != Some(f.hash.as_str()) {
                        return Ok(f.clone());
                    }
                }
                let Some(me) = self.me.upgrade() else {
                    return Err(DISPOSED.to_string());
                };
                let (tx, rx) = watch::channel(None);
                entry.inflight = Some(rx.clone());
                let last_hash = entry.frame.as_ref().map(|f| f.hash.clone());
                let grab = Grab {
                    key: key.to_string(),
                    monitor,
                    settings,
                    last_hash,
                };
                tokio::spawn(me.grab(grab, tx));
                rx
            }
        };
        let settled = match rx.wait_for(Option::is_some).await {
            Ok(v) => (*v).clone(),
            Err(_) => None,
        };
        settled.unwrap_or_else(|| Err(DISPOSED.to_string()))
    }

    async fn grab(self: Arc<Self>, g: Grab, tx: watch::Sender<CaptureResult>) {
        let started = Instant::now();
        let s = g.settings;
        let mut args = json!({"monitor": g.monitor, "maxWidth": s.max_width,
            "quality": s.quality, "cursor": false});
        if let Some(h) = &g.last_hash {
            args["lastHash"] = Value::String(h.clone());
        }
        let answer = self.helper.call("grab", args, GRAB_TIMEOUT).await;
        let parsed = answer.and_then(|r| parse_grab(&r));
        let result = {
            let mut st = lock(&self.state);
            let entry = st.captures.get(&g.key);
            let cached = entry.and_then(|e| e.frame.as_ref()).map(|f| f.data.clone());
            let result = parsed.and_then(|p| match p.data.or(cached) {
                Some(data) => Ok(Frame {
                    hash: p.hash,
                    data,
                    width: p.width,
                    height: p.height,
                    cursor: p.cursor,
                    at: started,
                }),
                None => Err("grab reported unchanged without a cached frame".to_string()),
            });
            if let Some(entry) = st.captures.get_mut(&g.key) {
                entry.inflight = None;
                if let Ok(frame) = &result {
                    entry.frame = Some(frame.clone());
                }
            }
            result
        };
        let _ = tx.send(Some(result));
    }
}

/// A grab to make.
struct Grab {
    key: String,
    monitor: i64,
    settings: Settings,
    last_hash: Option<String>,
}

fn start_result(info: &Value, s: Settings) -> Value {
    json!({"monitor": info, "fps": num(s.fps), "quality": s.quality, "maxWidth": s.max_width})
}

/// The first, locked, part of a tick.
fn first_look(s: &mut Stream, backed_up: bool) -> Plan {
    let now = Instant::now();
    // A lost ack must not stall the stream forever.
    let alive = |(_, at): &(u32, Instant)| now.duration_since(*at) <= ACK_TIMEOUT;
    s.in_flight.retain(alive);
    let interval = s.interval_ms();
    if s.in_flight.len() >= MAX_IN_FLIGHT || backed_up {
        // Flow control: no capture; an ack wakes the stream early. The pointer is still polled
        // (a tiny event) unless the socket itself is backed up.
        s.blocked = true;
        let poll = !backed_up && !s.cursor_polling && s.seq != 0 && s.frame_current;
        if poll {
            s.cursor_polling = true;
        }
        s.schedule(interval);
        return Plan::Blocked {
            poll,
            monitor: s.monitor,
        };
    }
    s.blocked = false;
    s.busy = true;
    // Deadline-based cadence: a late wake-up is made up on the next frame, but more than one
    // interval behind restarts the schedule from now (never a burst).
    let behind = s
        .next_at
        .is_none_or(|at| now.saturating_duration_since(at).as_secs_f64() * 1000.0 > interval);
    let base = s.next_at.filter(|_| !behind).unwrap_or(now);
    s.next_at = Some(base + millis(interval));
    Plan::Capture {
        key: s.key(),
        monitor: s.monitor,
        settings: s.settings,
        max_age_ms: interval * 0.75,
        seen: s.last_hash.clone(),
    }
}

/// While the stream is held back: only the pointer (the helper resolves the monitor's current
/// rectangle itself, as a grab does).
async fn poll_cursor(screen: Arc<Screen>, client: Client, id: u64, monitor: i64) {
    let args = json!({ "monitor": monitor });
    let answer = screen.helper.call("cursor", args, CURSOR_TIMEOUT).await;
    {
        let mut st = lock(&screen.state);
        let disposed = st.disposed;
        if let Some(s) = st.streams.get_mut(&client).filter(|s| s.id == id) {
            s.cursor_polling = false;
            if let Ok(r) = &answer {
                let same = r.get("monitor").and_then(Value::as_f64) == Some(s.monitor as f64);
                if !disposed && same {
                    let cursor = normalize_cursor(r.get("pointer"));
                    if let Some(emit) = s.maybe_cursor(&client, cursor) {
                        let _ = screen.emits.send(emit);
                    }
                }
            }
        }
    }
    if let Err(e) = answer {
        screen.log.debug(&format!("cursor poll failed: {e}"));
    }
}

/// A stream's timer: runs its ticks one at a time until the stream is stopped or replaced.
async fn run_stream(screen: Arc<Screen>, client: Client, id: u64) {
    loop {
        let (due, wake) = {
            let st = lock(&screen.state);
            match st.streams.get(&client) {
                Some(s) if s.id == id && !st.disposed => (s.due, Arc::clone(&s.wake)),
                _ => return,
            }
        };
        let Some(at) = due else {
            wake.notified().await;
            continue;
        };
        if at > Instant::now() {
            let sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(at));
            tokio::select! {
                () = sleep => {}
                () = wake.notified() => continue,
            }
        }
        let fire = {
            let mut st = lock(&screen.state);
            match st.streams.get_mut(&client) {
                Some(s) if s.id == id => {
                    let now = Instant::now();
                    let ready = s.due.is_some_and(|d| d <= now);
                    if ready {
                        s.due = None;
                    }
                    ready
                }
                _ => return,
            }
        };
        if fire {
            screen.tick(&client, id).await;
        }
    }
}

/// Sends the emissions in order; a client that cannot be reached any more stops its stream.
async fn send_loop(screen: Weak<Screen>, sink: FrameSink, mut rx: mpsc::UnboundedReceiver<Emit>) {
    while let Some(e) = rx.recv().await {
        if sink(&e.client, &e.meta, e.frame.as_deref()) {
            continue;
        }
        if let Some(screen) = screen.upgrade() {
            screen.stop_stream(&e.client, "send failed: the client is gone");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helper::{DryRun, OpFuture, OpResult, ScriptFn};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    const VECTORS: &str = include_str!("../../../agent/test/vectors/screen-frame.json");
    const DISPLAY: &str = r"\\.\DISPLAY1";
    const C1: Option<&str> = Some("c1");
    const NOBODY: Option<&str> = Some("nobody");

    type Sent = Arc<Mutex<Vec<(String, Value, Option<Vec<u8>>)>>>;
    type Lines = Arc<Mutex<Vec<String>>>;
    type Counter = Arc<AtomicU64>;

    fn hex(s: &str) -> Vec<u8> {
        let digits = |i: usize| u8::from_str_radix(&s[i..i + 2], 16).unwrap();
        (0..s.len()).step_by(2).map(digits).collect()
    }

    fn u32_of(v: &Value) -> u32 {
        u32::try_from(v.as_u64().unwrap()).unwrap()
    }

    #[test]
    fn the_shared_frame_vectors() {
        let v: Value = serde_json::from_str(VECTORS).unwrap();
        assert_eq!(v["headerBytes"], FRAME_HEADER_BYTES);
        assert_eq!(v["type"], FRAME_TYPE_SCREEN);
        for case in v["cases"].as_array().unwrap() {
            let monitor = case["monitor"].as_i64().unwrap();
            let jpeg = hex(case["jpeg"].as_str().unwrap());
            let frame = encode_frame(u32_of(&case["seq"]), monitor, &jpeg);
            assert_eq!(frame, hex(case["frame"].as_str().unwrap()), "{case}");
        }
        for pair in v["seqNext"].as_array().unwrap() {
            assert_eq!(next_seq(u32_of(&pair[0])), u32_of(&pair[1]));
        }
    }

    #[test]
    fn defaults_settings_and_cursors() {
        assert_eq!(screen_defaults(&json!({})), Settings::default());
        let config = json!({"screen": {"fps": 100, "quality": "33.5", "maxWidth": null}});
        let want = Settings {
            fps: 15.0,
            quality: 34,
            max_width: 320,
        };
        assert_eq!(screen_defaults(&config), want);
        let config = json!({"screen": [1]});
        assert_eq!(screen_defaults(&config), Settings::default());
        let p = json!({"fps": 0.1, "maxWidth": 1000.5});
        let s = stream_settings(&p, want).unwrap();
        assert_eq!((s.fps, s.quality, s.max_width), (0.2, 34, 1001));
        let e = stream_settings(&json!({"fps": "2"}), want).unwrap_err();
        assert_eq!(e.message, "invalid params: fps must be a number");
        let c = normalize_cursor(Some(&json!({"x": 1.5, "y": 0.25, "visible": 0})));
        assert_eq!(c, json!({"x": 1, "y": 0.25, "visible": true}));
        assert_eq!(cursor_key(&c), "1,0.25,1");
        let hidden = json!({"x": 0, "y": 0, "visible": false});
        assert_eq!(cursor_key(&normalize_cursor(Some(&hidden))), "0,0,0");
        let text_x = json!({"x": "1", "y": 0});
        assert_eq!(normalize_cursor(Some(&text_x)), Value::Null);
        assert_eq!(cursor_key(&Value::Null), "null");
    }

    /// A scripted helper: one 1920×1080 monitor (listing it takes 100 ms); a grab's hash is
    /// `h<version>` (`unchanged` when the caller has it), its pointer at `pointer`/100; version
    /// 999 fails the grab, 998 answers without image data.
    fn script(version: &Counter, pointer: &Counter, grabs: &Counter) -> ScriptFn {
        let version = Arc::clone(version);
        let pointer = Arc::clone(pointer);
        let grabs = Arc::clone(grabs);
        Arc::new(move |op: String, args: Value| -> OpFuture {
            let v = version.load(Ordering::SeqCst);
            let x = pointer.load(Ordering::SeqCst) as f64 / 100.0;
            let at = json!({"x": x, "y": 0.5, "visible": true});
            if op == "grab" {
                grabs.fetch_add(1, Ordering::SeqCst);
            }
            Box::pin(answer(op, args, v, at))
        })
    }

    async fn answer(op: String, args: Value, v: u64, at: Value) -> OpResult {
        match op.as_str() {
            "monitors" => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let m = json!({"index": 0, "name": DISPLAY, "x": 0, "y": 0, "width": 1920,
                    "height": 1080, "primary": true});
                Ok(json!([m]))
            }
            "cursor" => Ok(json!({"monitor": args["monitor"], "pointer": at})),
            "grab" if v == 999 => Err("the desktop is locked".to_string()),
            "grab" if v == 998 => Ok(json!({"hash": "x"})),
            "grab" => {
                let hash = format!("h{v}");
                let mut r = json!({"hash": hash, "width": 1280, "height": 720, "pointer": at});
                if args.get("lastHash") == Some(&json!(hash)) {
                    r["unchanged"] = Value::Bool(true);
                } else {
                    r["data"] = json!("AAEC");
                }
                Ok(r)
            }
            _ => Ok(Value::Bool(true)),
        }
    }

    struct Rig {
        screen: Arc<Screen>,
        sent: Sent,
        lines: Lines,
        version: Counter,
        pointer: Counter,
        backed: Arc<AtomicBool>,
        grabs: Counter,
    }

    /// Call inside a runtime.
    fn rig(keep_alive: Duration) -> Rig {
        let lines: Lines = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&lines);
        let log_sink = move |l: &str| seen.lock().unwrap().push(l.to_string());
        let log = Log::with_debug(Arc::new(log_sink), true);
        let version = Counter::default();
        let pointer = Arc::new(AtomicU64::new(10));
        let grabs = Counter::default();
        let helper = Helper::scripted(script(&version, &pointer, &grabs), log.clone());
        let dry = Arc::new(DryRun::new(&log));
        let input = Input::new(Arc::clone(&helper), dry, &log);
        let sent: Sent = Arc::new(Mutex::new(Vec::new()));
        let out = Arc::clone(&sent);
        let sink: FrameSink = Arc::new(move |c: &Client, meta: &Value, frame: Option<&[u8]>| {
            let entry = (c.id.clone(), meta.clone(), frame.map(<[u8]>::to_vec));
            out.lock().unwrap().push(entry);
            c.id != "gone"
        });
        let backed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&backed);
        let backed_up: BackedUp = Arc::new(move |_c: &Client| flag.load(Ordering::SeqCst));
        let parts = (sink, backed_up);
        let defaults = Settings::default();
        let screen = Screen::build(helper, input, &log, defaults, parts, keep_alive);
        Rig {
            screen,
            sent,
            lines,
            version,
            pointer,
            backed,
            grabs,
        }
    }

    fn client(id: &str) -> Client {
        Client {
            link: 1,
            id: id.to_string(),
        }
    }

    impl Rig {
        async fn call(&self, m: &str, p: Value, c: Option<&str>) -> Reply {
            self.screen.dispatch(m, p, c.map(client)).unwrap().await
        }

        async fn ok(&self, m: &str, p: Value, c: Option<&str>) -> Value {
            self.call(m, p, c).await.unwrap()
        }

        async fn err(&self, m: &str, p: Value, c: Option<&str>) -> String {
            self.call(m, p, c).await.unwrap_err().message
        }

        fn streams(&self) -> Value {
            self.screen.status()["screen"]["streams"].clone()
        }

        /// The seq of the frames sent so far.
        fn frames(&self) -> Vec<u64> {
            let sent = self.sent.lock().unwrap();
            let frames = sent.iter().filter(|(_, _, f)| f.is_some());
            frames.filter_map(|(_, m, _)| m["seq"].as_u64()).collect()
        }

        fn metas(&self) -> Vec<Value> {
            let sent = self.sent.lock().unwrap();
            sent.iter().map(|(_, meta, _)| meta.clone()).collect()
        }

        /// A meta with this seq and pointer x was sent.
        fn has_meta(&self, seq: u64, x: f64) -> bool {
            let hit = |m: &Value| m["seq"] == seq && m["cursor"]["x"] == x;
            self.metas().iter().any(hit)
        }

        fn log_lines(&self) -> Vec<String> {
            self.lines.lock().unwrap().clone()
        }

        fn logged(&self, want: &str) -> bool {
            self.log_lines().iter().any(|l| l.ends_with(want))
        }

        fn mentions(&self, part: &str) -> bool {
            self.log_lines().iter().any(|l| l.contains(part))
        }
    }

    async fn until(what: &str, check: impl Fn() -> bool) {
        for _ in 0..300 {
            if check() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {what}");
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn a_stream_with_flow_control() {
        rt().block_on(async {
            let r = rig(Duration::from_secs(60));
            let started = r.ok("screen.start", json!({"fps": 15}), C1).await;
            assert_eq!(started["fps"], 15);
            assert_eq!(started["quality"], 50);
            assert_eq!(started["maxWidth"], 1280);
            assert_eq!(started["monitor"]["width"], 1920);
            until("the first frame", || r.frames() == [1]).await;
            let (id, meta, frame) = r.sent.lock().unwrap()[0].clone();
            assert_eq!(id, "c1");
            let cursor = json!({"x": 0.1, "y": 0.5, "visible": true});
            let want = json!({"seq": 1, "monitor": 0, "width": 1280, "height": 720,
                "cursor": cursor});
            assert_eq!(meta, want);
            assert_eq!(frame.unwrap(), encode_frame(1, 0, &[0, 1, 2]));
            assert_eq!(r.streams(), 1);
            assert_eq!(r.screen.streaming(1), ["c1"]);
            assert!(r.screen.streaming(2).is_empty());
            // Same image, the pointer moved: a cursor-only meta with the same seq.
            r.pointer.store(30, Ordering::SeqCst);
            until("a cursor-only meta", || r.metas().len() == 2).await;
            let last = r.metas()[1].clone();
            assert_eq!(last["seq"], 1);
            assert_eq!(last["cursor"]["x"], 0.3);
            assert_eq!(r.frames(), [1]);
            // A new image: frame 2; two un-acked frames hold the stream back.
            r.version.store(1, Ordering::SeqCst);
            until("frame 2", || r.frames() == [1, 2]).await;
            r.version.store(2, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(r.frames(), [1, 2], "held back");
            // The pointer is still polled while held back.
            r.pointer.store(60, Ordering::SeqCst);
            until("a polled cursor", || r.has_meta(2, 0.6)).await;
            assert_eq!(r.ok("screen.ack", json!({"seq": 2}), C1).await, true);
            until("frame 3", || r.frames() == [1, 2, 3]).await;
            // Backed up: nothing at all, not even the pointer (a capture under way finishes).
            r.backed.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(200)).await;
            r.ok("screen.ack", json!({"seq": 3}), C1).await;
            r.version.store(3, Ordering::SeqCst);
            r.pointer.store(70, Ordering::SeqCst);
            let before = r.metas().len();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(r.metas().len(), before);
            r.backed.store(false, Ordering::SeqCst);
            until("frame 4", || r.frames() == [1, 2, 3, 4]).await;
            assert_eq!(r.ok("screen.stop", json!({}), C1).await, true);
            assert_eq!(r.streams(), 0);
            r.version.store(4, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(r.frames(), [1, 2, 3, 4], "stopped");
            assert!(r.logged("[screen] stream stopped for client c1 (screen.stop)"));
        });
    }

    #[test]
    fn keep_alive_errors_and_recovery() {
        rt().block_on(async {
            let r = rig(Duration::from_millis(150));
            r.ok("screen.start", json!({"fps": 15}), C1).await;
            until("the first frame", || r.frames() == [1]).await;
            r.ok("screen.ack", json!({"seq": 1}), C1).await;
            // Nothing changed, yet a frame after the keep-alive.
            until("a keep-alive frame", || r.frames() == [1, 2]).await;
            r.ok("screen.ack", json!({"seq": 2}), C1).await;
            r.version.store(999, Ordering::SeqCst);
            let failed = "[screen] capture failed (1x): the desktop is locked";
            until("the error line", || r.logged(failed)).await;
            r.version.store(5, Ordering::SeqCst);
            let recovered = "[screen] capture recovered after ";
            until("the recovery line", || r.mentions(recovered)).await;
            until("a new frame", || r.frames().len() >= 3).await;
            assert!(r.grabs.load(Ordering::SeqCst) >= 4);
        });
    }

    #[test]
    fn starts_stops_and_snapshots() {
        rt().block_on(async {
            let r = rig(Duration::from_secs(60));
            let e = r.err("screen.start", json!({}), None).await;
            assert_eq!(e, "screen.start requires a client socket");
            let e = r.err("screen.start", json!({"monitor": 3}), C1).await;
            assert_eq!(e, "no such monitor: 3 (have 1)");
            let e = r.err("screen.ack", json!({"seq": -1}), C1).await;
            assert_eq!(e, "invalid params: seq must be a non-negative integer");
            let acked = r.ok("screen.ack", json!({"seq": 4}), NOBODY).await;
            assert_eq!(acked, true);
            // A stop while screen.start resolves the monitor wins.
            let c2 = || Some(client("c2"));
            let pending = r.screen.dispatch("screen.start", json!({}), c2());
            let stop = r.screen.dispatch("screen.stop", json!({}), c2());
            let (started, stopped) = tokio::join!(pending.unwrap(), stop.unwrap());
            assert_eq!(stopped.unwrap(), true);
            let started = started.unwrap();
            assert_eq!(started["stopped"], true);
            assert_eq!(started["monitor"]["name"], DISPLAY);
            assert_eq!(r.streams(), 0);
            // The whole desktop; a second start updates the stream in place.
            let c3 = Some("c3");
            let started = r.ok("screen.start", json!({"monitor": -1}), c3).await;
            assert_eq!(started["monitor"]["name"], "All displays");
            let again = r.ok("screen.start", json!({"quality": 80}), c3).await;
            assert_eq!(again["quality"], 80);
            assert_eq!(again["monitor"]["index"], -1);
            assert_eq!(r.streams(), 1);
            let p = json!({"quality": 5});
            let snap = r.ok("screen.snapshot", p, None).await;
            let want = json!({"mime": "image/jpeg", "data": "AAEC", "width": 1280,
                "height": 720});
            assert_eq!(snap, want);
            r.version.store(998, Ordering::SeqCst);
            let e = r.err("screen.snapshot", json!({}), None).await;
            assert_eq!(e, "capture failed");
            let list = r.ok("screen.monitors", json!({}), None).await;
            assert_eq!(list.as_array().unwrap().len(), 1);
            // The client closes: its stream ends.
            r.screen.on_client_closed(&client("c3"));
            assert_eq!(r.streams(), 0);
            r.screen.dispose();
            let e = r.err("screen.start", json!({}), C1).await;
            assert_eq!(e, "screen module disposed");
        });
    }

    #[test]
    fn an_unreachable_client_stops_its_stream() {
        rt().block_on(async {
            let r = rig(Duration::from_secs(60));
            r.ok("screen.start", json!({}), Some("gone")).await;
            until("the stream to stop", || r.streams() == 0).await;
            assert_eq!(r.frames(), [1]);
            let want = "stream stopped for client gone (send failed: the client is gone)";
            assert!(r.logged(want));
            let nope = r.screen.dispatch("screen.nope", json!({}), None);
            assert!(nope.is_none());
        });
    }
}
