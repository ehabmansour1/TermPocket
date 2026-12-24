//! Our own WebSocket server side (RFC 6455; m67 D8, §6.5), with the rules Node's `ws` 8 applies
//! to the engine's sockets: the handshake checks and their refusals, masks required (1002), RSV
//! and opcode rules (1002), UTF-8 text and close reasons (1007), 16 MiB per message (1009),
//! close codes, the echo of a peer's close, a 30 s close timeout, the drain of what a peer still
//! sends after a protocol failure, permessage-deflate on `/ws` (wsdeflate.rs) and the 25 s
//! liveness ping (a socket that did not answer the last one is terminated).
//!
//! A socket is a [`WsTransport`]: an [`OutQueue`] (sends, close, terminate, buffered amount) and
//! a stream of [`Inbound`] messages that always ends with exactly one `Closed`. conn.rs runs the
//! JSON-RPC on it; relaybridge.rs builds the same transport over a relay leg ([`pipe`]).

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::{Buf, Bytes, BytesMut};
use futures_util::StreamExt;
use http::{HeaderMap, Method};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufWriter};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::codec::{Decoder, FramedRead};

use crate::wsdeflate::{self, Deflater, InflateError, Inflater, Params};

/// `maxPayload` of the engine's servers (server.js:954): per message, compressed or not.
pub(crate) const MAX_PAYLOAD: usize = 16 * 1024 * 1024;
/// The liveness ping period (server.js HEARTBEAT_MS).
pub(crate) const PING_EVERY: Duration = Duration::from_secs(25);
/// How long a close we sent waits for the peer's, and how long a socket that failed keeps
/// draining (ws `closeTimeout`).
const CLOSE_TIMEOUT: Duration = Duration::from_secs(30);
/// The buffer a socket that failed reads (and drops) the rest of its input with.
const DRAIN_CHUNK: usize = 16 * 1024;
/// Inbound messages waiting for the connection's reader.
const INBOUND_QUEUE: usize = 64;
/// A close reason is at most 123 bytes (RFC 6455 §5.5).
const MAX_REASON: usize = 123;

const OPEN: u8 = 0;
const CLOSING: u8 = 1;
const CLOSED: u8 = 2;

/// What the socket received. `Closed` comes once, last: the close code and reason the peer sent
/// (1005 and "" for a close without a code), the code of a protocol failure, or 1006.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Inbound {
    Text(String),
    Binary(Vec<u8>),
    Closed(u16, String),
}

/// What the writer of a socket is asked to do.
#[derive(Debug)]
pub(crate) enum Out {
    /// A text message (compressed when deflate was negotiated and it is long enough).
    Text(Bytes),
    /// A binary message, never compressed (`compress: false`, §6.5).
    Binary(Bytes),
    /// Our close (first call only; the state is already CLOSING).
    Close(u16, String),
    /// The answer to a ping.
    Pong(Bytes),
    /// The peer's close arrived: echo it unless we sent ours, then end the socket.
    PeerClose(Option<(u16, String)>),
    /// A protocol failure: send a close with this code and end the socket's write side (its
    /// read side drains, read_loop).
    Fail(u16),
    /// The peer ended its side without a close frame (ws `socketOnEnd`): write what is queued,
    /// then end the socket.
    End,
}

struct Shared {
    queued: AtomicUsize,
    state: AtomicU8,
    alive: AtomicBool,
    kill: watch::Sender<bool>,
    /// Keeps a message pair (screen meta + frame) together in the queue.
    order: Mutex<()>,
}

impl Shared {
    fn closing(&self) -> bool {
        let (state, o) = (&self.state, Ordering::SeqCst);
        state.compare_exchange(OPEN, CLOSING, o, o).is_ok()
    }
}

/// The sending side of a socket (cheap to clone).
#[derive(Clone)]
pub(crate) struct OutQueue {
    tx: mpsc::UnboundedSender<Out>,
    shared: Arc<Shared>,
}

impl OutQueue {
    /// Queues a text message; false once the socket is closing.
    pub(crate) fn text(&self, data: Bytes) -> bool {
        let n = data.len();
        self.data(n, Out::Text(data))
    }

    /// Queues a binary message (never compressed); false once the socket is closing.
    pub(crate) fn binary(&self, data: Bytes) -> bool {
        let n = data.len();
        self.data(n, Out::Binary(data))
    }

    /// Queues a text message and then, right behind it, a binary one (the screen's
    /// `screen.meta` + frame); false once the socket is closing.
    pub(crate) fn text_then_binary(&self, text: Bytes, bin: Option<Bytes>) -> bool {
        let _order = crate::util::lock(&self.shared.order);
        let n = text.len();
        if !self.push(n, Out::Text(text)) {
            return false;
        }
        match bin {
            Some(b) => {
                let n = b.len();
                self.push(n, Out::Binary(b))
            }
            None => true,
        }
    }

    fn data(&self, n: usize, out: Out) -> bool {
        let _order = crate::util::lock(&self.shared.order);
        self.push(n, out)
    }

    fn push(&self, n: usize, out: Out) -> bool {
        if !self.is_open() {
            return false;
        }
        self.shared.queued.fetch_add(n, Ordering::SeqCst);
        if self.tx.send(out).is_err() {
            self.sent(n);
            return false;
        }
        true
    }

    /// Starts the closing handshake (ws `close(code, reason)`); only the first call counts.
    pub(crate) fn close(&self, code: u16, reason: &str) {
        if self.shared.closing() {
            let reason = crate::util::cut_bytes(reason, MAX_REASON).to_string();
            let _ = self.tx.send(Out::Close(code, reason));
        }
    }

    /// Destroys the socket now (ws `terminate()`).
    pub(crate) fn terminate(&self) {
        self.shared.closing();
        self.shared.kill.send_replace(true);
    }

    /// Bytes queued and not yet written (ws `bufferedAmount`).
    pub(crate) fn buffered(&self) -> usize {
        self.shared.queued.load(Ordering::SeqCst)
    }

    /// ws `readyState === OPEN`.
    pub(crate) fn is_open(&self) -> bool {
        self.shared.state.load(Ordering::SeqCst) == OPEN
    }

    /// The socket is gone (its `Closed` was or is being delivered).
    #[cfg(test)]
    fn is_closed(&self) -> bool {
        self.shared.state.load(Ordering::SeqCst) == CLOSED
    }

    /// A writer took `n` queued bytes.
    pub(crate) fn sent(&self, n: usize) {
        let sub = |q: usize| Some(q.saturating_sub(n));
        let queued = &self.shared.queued;
        // fetch_update is try_update on the newest Rust only; keep the name every toolchain has.
        #[allow(deprecated)]
        let _ = queued.fetch_update(Ordering::SeqCst, Ordering::SeqCst, sub);
    }

    /// The peer started closing (a transport saw its close).
    pub(crate) fn mark_closing(&self) {
        self.shared.closing();
    }

    /// The transport ended.
    pub(crate) fn mark_closed(&self) {
        self.shared.state.store(CLOSED, Ordering::SeqCst);
    }

    /// Resolves once the socket was terminated.
    pub(crate) fn kill_signal(&self) -> watch::Receiver<bool> {
        self.shared.kill.subscribe()
    }

    /// The peer answered a ping.
    fn pong(&self) {
        self.shared.alive.store(true, Ordering::SeqCst);
    }

    /// Queues an internal frame (pong, echo of a close, failure).
    fn control(&self, out: Out) {
        let _ = self.tx.send(out);
    }
}

/// Waits until `kill` is set (or its sender is gone).
pub(crate) async fn killed(kill: &mut watch::Receiver<bool>) {
    let _ = kill.wait_for(|k| *k).await;
}

/// A socket: sends through `out`, messages from `inbound` (ending with one `Closed`).
pub(crate) struct WsTransport {
    pub out: OutQueue,
    pub inbound: mpsc::Receiver<Inbound>,
}

/// The other end of a [`pipe`]: what a transport implementation drives.
pub(crate) struct PipeEnd {
    pub rx: mpsc::UnboundedReceiver<Out>,
    pub inbound: mpsc::Sender<Inbound>,
    pub queue: OutQueue,
}

/// A transport whose wire is implemented elsewhere (the relay leg, relaybridge.rs).
pub(crate) fn pipe() -> (WsTransport, PipeEnd) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (in_tx, in_rx) = mpsc::channel(INBOUND_QUEUE);
    let (kill, _) = watch::channel(false);
    let shared = Arc::new(Shared {
        queued: AtomicUsize::new(0),
        state: AtomicU8::new(OPEN),
        alive: AtomicBool::new(true),
        kill,
        order: Mutex::new(()),
    });
    let queue = OutQueue { tx, shared };
    let transport = WsTransport {
        out: queue.clone(),
        inbound: in_rx,
    };
    let end = PipeEnd {
        rx,
        inbound: in_tx,
        queue,
    };
    (transport, end)
}

/// How a socket runs.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Opts {
    /// The negotiated permessage-deflate, if any.
    pub deflate: Option<Params>,
    /// Send the liveness ping.
    pub ping: bool,
    /// The message size limit (1009 above it).
    pub max: usize,
}

/// Runs the WebSocket protocol on an upgraded connection (the 101 was already sent).
pub(crate) fn serve<T>(io: T, opts: Opts) -> WsTransport
where
    T: AsyncRead + AsyncWrite + Send + 'static,
{
    let (transport, end) = pipe();
    let (read, write) = tokio::io::split(io);
    let deflate = opts.deflate;
    let dec = Receiver {
        inflater: deflate.map(|p| Inflater::new(p.client_no_context_takeover)),
        max: opts.max,
        frag: None,
    };
    let writer = Writer {
        w: BufWriter::with_capacity(64 * 1024, write),
        deflate: deflate.map(|p| Deflater::new(p.server_no_context_takeover)),
        queue: end.queue.clone(),
        close_sent: false,
        deadline: None,
    };
    let queue = end.queue.clone();
    let rx = end.rx;
    let ping = opts.ping;
    let writing = tokio::spawn(async move {
        let mut kill = queue.kill_signal();
        let clean = tokio::select! {
            clean = writer.run(rx, ping) => clean,
            _ = killed(&mut kill) => false,
        };
        // A clean end wrote our last frame and shut the write side down, and the read side may
        // still drain (a protocol failure, read_loop). Anything else destroys the socket.
        if !clean {
            queue.terminate();
        }
    });
    tokio::spawn(read_loop(read, dec, end.queue, end.inbound, writing));
    transport
}

/// Reads the socket's messages; after a protocol failure, drains its input (`Closed` first).
/// The inbound stream ends (`None`) once the read side is done.
async fn read_loop<R: AsyncRead + Unpin>(
    io: R,
    dec: Receiver,
    queue: OutQueue,
    tx: mpsc::Sender<Inbound>,
    writing: JoinHandle<()>,
) {
    let mut kill = queue.kill_signal();
    let mut frames = FramedRead::with_capacity(io, dec, 16 * 1024);
    let mut drain_until = None;
    let (code, reason) = loop {
        let item = tokio::select! {
            biased;
            _ = killed(&mut kill) => break (1006, String::new()),
            f = frames.next() => f,
        };
        let msg = match item {
            // The writer holds the write half: it must end too, or a socket without the ping
            // (`/__echo`) keeps its task, buffers, deflate state and connection forever.
            None => {
                queue.mark_closing();
                queue.control(Out::End);
                break (1006, String::new());
            }
            // ws `socketOnError`: the socket is destroyed.
            Some(Err(ReadErr::Io)) => {
                queue.terminate();
                break (1006, String::new());
            }
            // ws `receiverOnError`: our close goes out, then the socket drains (below).
            Some(Err(ReadErr::Proto(code))) => {
                queue.mark_closing();
                queue.control(Out::Fail(code));
                drain_until = Some(Instant::now() + CLOSE_TIMEOUT);
                break (code, String::new());
            }
            Some(Ok(m)) => m,
        };
        let inbound = match msg {
            Msg::Ping(p) => {
                queue.control(Out::Pong(p));
                continue;
            }
            Msg::Pong => {
                queue.pong();
                continue;
            }
            Msg::Close(c) => {
                queue.mark_closing();
                queue.control(Out::PeerClose(c.clone()));
                break c.unwrap_or((1005, String::new()));
            }
            Msg::Text(t) => Inbound::Text(t),
            Msg::Binary(b) => Inbound::Binary(b),
        };
        let delivered = tokio::select! {
            biased;
            _ = killed(&mut kill) => false,
            r = tx.send(inbound) => r.is_ok(),
        };
        if !delivered {
            queue.terminate();
            break (1006, String::new());
        }
    };
    queue.mark_closed();
    let _ = tx.send(Inbound::Closed(code, reason)).await;
    if let Some(deadline) = drain_until {
        drain(frames.into_inner(), &queue, &mut kill, writing, deadline).await;
    }
}

/// ws `receiverOnError`: after a protocol failure nothing more is parsed, but the socket is still
/// read and what arrives is dropped (its data listener removed, the socket resumed) until the peer
/// ends its side, the socket fails or the close timeout passes. A socket closed with unread input
/// is reset by the OS, and a peer still sending (a frame over 16 MiB) loses our close frame: it
/// saw 1006, not 1009.
async fn drain<R: AsyncRead + Unpin>(
    mut io: R,
    queue: &OutQueue,
    kill: &mut watch::Receiver<bool>,
    writing: JoinHandle<()>,
    deadline: Instant,
) {
    let mut buf = vec![0u8; DRAIN_CHUNK];
    let timer = tokio::time::sleep_until(deadline);
    tokio::pin!(timer);
    let ended = loop {
        let read = tokio::select! {
            biased;
            _ = killed(kill) => return,
            _ = &mut timer => break false,
            r = io.read(&mut buf) => r,
        };
        match read {
            Ok(0) => break true,
            Ok(_) => {}
            Err(_) => break false,
        }
    };
    // The peer ended its side: what we queued (our close first) is still written, within the close
    // timeout (ws `socketOnEnd` ends the socket after its writes; the close timer destroys it).
    if ended && tokio::time::timeout_at(deadline, writing).await.is_ok() {
        return;
    }
    queue.terminate();
}

/// A frame header, already checked.
struct Head {
    fin: bool,
    rsv1: bool,
    opcode: u8,
    mask: [u8; 4],
    size: usize,
    len: usize,
}

/// A message being received in fragments.
struct Frag {
    opcode: u8,
    compressed: bool,
    data: Vec<u8>,
}

/// One received message or control frame.
#[derive(Debug)]
enum Msg {
    Text(String),
    Binary(Vec<u8>),
    Ping(Bytes),
    Pong,
    Close(Option<(u16, String)>),
}

/// Why reading stopped.
#[derive(Debug)]
enum ReadErr {
    /// The transport failed (the error itself is not needed: the socket ends 1006).
    Io,
    /// A protocol failure with its close code.
    Proto(u16),
}

impl From<io::Error> for ReadErr {
    fn from(_: io::Error) -> ReadErr {
        ReadErr::Io
    }
}

/// The receiving side: frames, fragments, inflation and validation (ws `Receiver`).
struct Receiver {
    inflater: Option<Inflater>,
    max: usize,
    frag: Option<Frag>,
}

/// A close code a peer may send (ws `isValidStatusCode`).
pub(crate) fn valid_close_code(code: u16) -> bool {
    let protocol = (1000..=1014).contains(&code) && !(1004..=1006).contains(&code);
    protocol || (3000..=4999).contains(&code)
}

impl Receiver {
    fn head(&self, src: &[u8]) -> Result<Option<Head>, ReadErr> {
        if src.len() < 2 {
            return Ok(None);
        }
        let (b0, b1) = (src[0], src[1]);
        let fin = b0 & 0x80 != 0;
        let rsv1 = b0 & 0x40 != 0;
        let opcode = b0 & 0x0f;
        if b0 & 0x30 != 0 || !matches!(opcode, 0 | 1 | 2 | 8 | 9 | 10) {
            return Err(ReadErr::Proto(1002));
        }
        let control = opcode >= 8;
        if rsv1 && (self.inflater.is_none() || control || opcode == 0) {
            return Err(ReadErr::Proto(1002));
        }
        if b1 & 0x80 == 0 {
            return Err(ReadErr::Proto(1002));
        }
        let (len, at) = match b1 & 0x7f {
            126 if src.len() < 4 => return Ok(None),
            126 => (u64::from(u16::from_be_bytes([src[2], src[3]])), 4),
            127 if src.len() < 10 => return Ok(None),
            127 => {
                let mut b = [0u8; 8];
                b.copy_from_slice(&src[2..10]);
                (u64::from_be_bytes(b), 10)
            }
            n => (u64::from(n), 2),
        };
        if control && (!fin || len > 125) {
            return Err(ReadErr::Proto(1002));
        }
        let starts = opcode == 1 || opcode == 2;
        if (opcode == 0 && self.frag.is_none()) || (starts && self.frag.is_some()) {
            return Err(ReadErr::Proto(1002));
        }
        if !control {
            let have = self.frag.as_ref().map_or(0, |f| f.data.len());
            let total = u64::try_from(have).unwrap_or(u64::MAX).saturating_add(len);
            if total > u64::try_from(self.max).unwrap_or(u64::MAX) {
                return Err(ReadErr::Proto(1009));
            }
        }
        if src.len() < at + 4 {
            return Ok(None);
        }
        let mask = [src[at], src[at + 1], src[at + 2], src[at + 3]];
        Ok(Some(Head {
            fin,
            rsv1,
            opcode,
            mask,
            size: at + 4,
            len: usize::try_from(len).unwrap_or(usize::MAX),
        }))
    }

    fn frame(&mut self, h: &Head, payload: Vec<u8>) -> Result<Option<Msg>, ReadErr> {
        match h.opcode {
            8 => close_frame(&payload).map(Some),
            9 => Ok(Some(Msg::Ping(Bytes::from(payload)))),
            10 => Ok(Some(Msg::Pong)),
            0 => {
                let Some(frag) = self.frag.as_mut() else {
                    return Err(ReadErr::Proto(1002));
                };
                frag.data.extend_from_slice(&payload);
                if !h.fin {
                    return Ok(None);
                }
                match self.frag.take() {
                    Some(f) => self.message(f).map(Some),
                    None => Err(ReadErr::Proto(1002)),
                }
            }
            _ => {
                let f = Frag {
                    opcode: h.opcode,
                    compressed: h.rsv1,
                    data: payload,
                };
                if h.fin {
                    return self.message(f).map(Some);
                }
                self.frag = Some(f);
                Ok(None)
            }
        }
    }

    fn message(&mut self, f: Frag) -> Result<Msg, ReadErr> {
        let data = match (f.compressed, self.inflater.as_mut()) {
            (true, Some(inf)) => inf.inflate(&f.data, self.max).map_err(|e| match e {
                InflateError::TooBig => ReadErr::Proto(1009),
                InflateError::Bad(_) => ReadErr::Proto(1007),
            })?,
            (true, None) => return Err(ReadErr::Proto(1002)),
            (false, _) => f.data,
        };
        if f.opcode == 2 {
            return Ok(Msg::Binary(data));
        }
        let text = String::from_utf8(data).map_err(|_| ReadErr::Proto(1007))?;
        Ok(Msg::Text(text))
    }
}

/// A close frame's payload: nothing, or a valid code and a UTF-8 reason.
fn close_frame(payload: &[u8]) -> Result<Msg, ReadErr> {
    if payload.is_empty() {
        return Ok(Msg::Close(None));
    }
    if payload.len() < 2 {
        return Err(ReadErr::Proto(1002));
    }
    let code = u16::from_be_bytes([payload[0], payload[1]]);
    if !valid_close_code(code) {
        return Err(ReadErr::Proto(1002));
    }
    let reason = std::str::from_utf8(&payload[2..]).map_err(|_| ReadErr::Proto(1007))?;
    Ok(Msg::Close(Some((code, reason.to_string()))))
}

impl Decoder for Receiver {
    type Item = Msg;
    type Error = ReadErr;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Msg>, ReadErr> {
        loop {
            let Some(h) = self.head(src)? else {
                return Ok(None);
            };
            let need = h.size.saturating_add(h.len);
            if src.len() < need {
                src.reserve(need - src.len());
                return Ok(None);
            }
            src.advance(h.size);
            let mut payload = src.split_to(h.len).to_vec();
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= h.mask[i & 3];
            }
            if let Some(m) = self.frame(&h, payload)? {
                return Ok(Some(m));
            }
        }
    }
}

/// A server frame header (never masked): FIN, RSV1 for a compressed message, the opcode, the
/// length.
fn frame_head(opcode: u8, rsv1: bool, len: usize) -> ([u8; 10], usize) {
    let mut h = [0u8; 10];
    let rsv = if rsv1 { 0x40 } else { 0 };
    h[0] = 0x80 | rsv | opcode;
    if len < 126 {
        h[1] = len as u8;
        (h, 2)
    } else if let Ok(short) = u16::try_from(len) {
        h[1] = 126;
        h[2..4].copy_from_slice(&short.to_be_bytes());
        (h, 4)
    } else {
        h[1] = 127;
        h[2..10].copy_from_slice(&(len as u64).to_be_bytes());
        (h, 10)
    }
}

enum Flow {
    Go,
    Done,
}

struct Writer<W> {
    w: BufWriter<W>,
    deflate: Option<Deflater>,
    queue: OutQueue,
    close_sent: bool,
    deadline: Option<Instant>,
}

impl<W: AsyncWrite + Unpin> Writer<W> {
    async fn frame(&mut self, opcode: u8, rsv1: bool, payload: &[u8]) -> io::Result<()> {
        let (h, n) = frame_head(opcode, rsv1, payload.len());
        self.w.write_all(&h[..n]).await?;
        self.w.write_all(payload).await
    }

    async fn close_frame(&mut self, close: Option<(u16, &str)>) -> io::Result<()> {
        self.close_sent = true;
        let mut body = Vec::new();
        if let Some((code, reason)) = close {
            body.extend_from_slice(&code.to_be_bytes());
            body.extend_from_slice(crate::util::cut_bytes(reason, MAX_REASON).as_bytes());
        }
        self.frame(8, false, &body).await?;
        self.w.flush().await
    }

    async fn handle(&mut self, out: Out) -> io::Result<Flow> {
        match out {
            Out::Text(data) => {
                self.queue.sent(data.len());
                if self.close_sent {
                    return Ok(Flow::Go);
                }
                let packed = match self.deflate.as_mut() {
                    Some(d) if data.len() >= wsdeflate::THRESHOLD => {
                        Some(d.compress(&data).map_err(io::Error::other)?)
                    }
                    _ => None,
                };
                match packed {
                    Some(p) => self.frame(1, true, &p).await?,
                    None => self.frame(1, false, &data).await?,
                }
            }
            Out::Binary(data) => {
                self.queue.sent(data.len());
                if !self.close_sent {
                    self.frame(2, false, &data).await?;
                }
            }
            Out::Pong(p) => {
                if !self.close_sent {
                    self.frame(10, false, &p).await?;
                }
            }
            Out::Close(code, reason) => {
                if !self.close_sent {
                    self.close_frame(Some((code, &reason))).await?;
                    self.deadline = Some(Instant::now() + CLOSE_TIMEOUT);
                }
            }
            Out::PeerClose(close) => {
                if !self.close_sent {
                    let echo = close.as_ref().map(|(c, r)| (*c, r.as_str()));
                    self.close_frame(echo).await?;
                }
                return Ok(Flow::Done);
            }
            Out::Fail(code) => {
                if !self.close_sent {
                    self.close_frame(Some((code, ""))).await?;
                }
                return Ok(Flow::Done);
            }
            Out::End => return Ok(Flow::Done),
        }
        Ok(Flow::Go)
    }

    /// Writes until the socket ends: true when it ended cleanly (the last frame written, then the
    /// write side shut down), false when the socket must be destroyed.
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Out>, ping: bool) -> bool {
        let mut ticker = tokio::time::interval_at(Instant::now() + PING_EVERY, PING_EVERY);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let until = self.deadline.unwrap_or_else(Instant::now);
            let first = tokio::select! {
                biased;
                o = rx.recv() => o,
                _ = ticker.tick(), if ping && !self.close_sent => {
                    if !self.queue.shared.alive.swap(false, Ordering::SeqCst) {
                        return false;
                    }
                    if self.frame(9, false, &[]).await.is_err() || self.w.flush().await.is_err() {
                        return false;
                    }
                    continue;
                }
                _ = tokio::time::sleep_until(until), if self.deadline.is_some() => return false,
            };
            let Some(mut out) = first else {
                return false;
            };
            loop {
                match self.handle(out).await {
                    Ok(Flow::Go) => {}
                    Ok(Flow::Done) => {
                        let _ = self.w.flush().await;
                        let _ = self.w.shutdown().await;
                        return true;
                    }
                    Err(_) => return false,
                }
                match rx.try_recv() {
                    Ok(next) => out = next,
                    Err(_) => break,
                }
            }
            if self.w.flush().await.is_err() {
                return false;
            }
        }
    }
}

/// A handshake ws would accept: the `Sec-WebSocket-Accept` value, the protocol echoed (the
/// first offered) and the negotiated deflate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Accept {
    pub accept: String,
    pub protocol: Option<String>,
    pub deflate: Option<Params>,
}

/// A handshake ws refuses (`abortHandshake`): the status and the text body; `version` adds
/// `Sec-WebSocket-Version: 13, 8`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub status: u16,
    pub message: &'static str,
    pub version: bool,
}

fn refuse(status: u16, message: &'static str) -> Refusal {
    Refusal {
        status,
        message,
        version: false,
    }
}

/// A header as Node reads it (latin1, repeated values joined with ", ").
fn joined(headers: &HeaderMap, name: &str) -> Option<String> {
    crate::peer::node_header(headers, name)
}

/// The request asks for an upgrade (Node's `upgrade` event: `Connection: upgrade` and an
/// `Upgrade` header).
pub(crate) fn is_upgrade(headers: &HeaderMap) -> bool {
    let connection = joined(headers, "connection").unwrap_or_default();
    headers.contains_key(http::header::UPGRADE) && connection.split(',').any(upgrade_token)
}

/// One `Connection` token is `upgrade`.
fn upgrade_token(t: &str) -> bool {
    t.trim().eq_ignore_ascii_case("upgrade")
}

/// A base64 character of a `Sec-WebSocket-Key`.
fn b64_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'+' || c == b'/'
}

/// A `tchar` of RFC 7230.
fn token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c)
}

/// ws `subprotocol.parse`: comma-separated tokens, no duplicates.
fn protocols(text: &str) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for p in text.split(',') {
        let p = p.trim_matches([' ', '\t']);
        if p.is_empty() || !p.chars().all(token_char) || out.iter().any(|q| q == p) {
            return None;
        }
        out.push(p.to_string());
    }
    Some(out)
}

/// `+value` for a version header (JavaScript's Number of a trimmed string).
fn version_number(text: &str) -> Option<f64> {
    let t = text.trim();
    if t.is_empty() {
        return Some(0.0);
    }
    t.parse::<f64>().ok()
}

/// The checks of ws 8 `handleUpgrade`, in its order; `deflate` offers permessage-deflate.
pub(crate) fn check_upgrade(m: &Method, h: &HeaderMap, deflate: bool) -> Result<Accept, Refusal> {
    if m != Method::GET {
        return Err(refuse(405, "Invalid HTTP method"));
    }
    let upgrade = joined(h, "upgrade");
    if upgrade.is_none_or(|u| !u.eq_ignore_ascii_case("websocket")) {
        return Err(refuse(400, "Invalid Upgrade header"));
    }
    let key = joined(h, "sec-websocket-key").unwrap_or_default();
    let kb = key.as_bytes();
    let key_ok = kb.len() == 24 && kb[..22].iter().all(|c| b64_char(*c)) && kb.ends_with(b"==");
    if !key_ok {
        return Err(refuse(400, "Missing or invalid Sec-WebSocket-Key header"));
    }
    let version = joined(h, "sec-websocket-version").and_then(|v| version_number(&v));
    if !matches!(version, Some(v) if v == 13.0 || v == 8.0) {
        return Err(Refusal {
            status: 400,
            message: "Missing or invalid Sec-WebSocket-Version header",
            version: true,
        });
    }
    let protocol = match joined(h, "sec-websocket-protocol") {
        None => None,
        Some(text) => match protocols(&text) {
            Some(list) => list.into_iter().next(),
            None => return Err(refuse(400, "Invalid Sec-WebSocket-Protocol header")),
        },
    };
    let offer = if deflate {
        joined(h, "sec-websocket-extensions")
    } else {
        None
    };
    Ok(Accept {
        accept: tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes()),
        protocol,
        deflate: offer.and_then(|o| wsdeflate::negotiate(&o)),
    })
}

/// The 101 answer of an accepted handshake (ws's header order).
pub(crate) fn accept_response(a: &Accept) -> http::response::Builder {
    let mut b = http::Response::builder()
        .status(http::StatusCode::SWITCHING_PROTOCOLS)
        .header(http::header::UPGRADE, "websocket")
        .header(http::header::CONNECTION, "Upgrade")
        .header(http::header::SEC_WEBSOCKET_ACCEPT, a.accept.as_str());
    if let Some(p) = &a.protocol {
        b = b.header(http::header::SEC_WEBSOCKET_PROTOCOL, p.as_str());
    }
    if let Some(d) = &a.deflate {
        b = b.header(http::header::SEC_WEBSOCKET_EXTENSIONS, d.response());
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;
    use tokio::net::{TcpListener, TcpStream};

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    const MASK: [u8; 4] = [0x11, 0x22, 0x33, 0x44];

    /// A client frame (masked).
    fn cframe(b0: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![b0];
        let n = payload.len();
        if n < 126 {
            out.push(0x80 | n as u8);
        } else if n <= 0xffff {
            out.push(0x80 | 126);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            out.push(0x80 | 127);
            out.extend_from_slice(&(n as u64).to_be_bytes());
        }
        out.extend_from_slice(&MASK);
        out.extend(payload.iter().enumerate().map(|(i, b)| b ^ MASK[i & 3]));
        out
    }

    /// One server frame: (first byte, payload).
    async fn sframe(c: &mut DuplexStream) -> (u8, Vec<u8>) {
        let mut h = [0u8; 2];
        c.read_exact(&mut h).await.unwrap();
        assert_eq!(h[1] & 0x80, 0, "server frames are not masked");
        let len = match h[1] & 0x7f {
            126 => {
                let mut b = [0u8; 2];
                c.read_exact(&mut b).await.unwrap();
                usize::from(u16::from_be_bytes(b))
            }
            127 => {
                let mut b = [0u8; 8];
                c.read_exact(&mut b).await.unwrap();
                u64::from_be_bytes(b) as usize
            }
            n => usize::from(n),
        };
        let mut p = vec![0u8; len];
        c.read_exact(&mut p).await.unwrap();
        (h[0], p)
    }

    fn close_payload(code: u16, reason: &str) -> Vec<u8> {
        let mut p = code.to_be_bytes().to_vec();
        p.extend_from_slice(reason.as_bytes());
        p
    }

    fn start(deflate: Option<Params>, max: usize) -> (WsTransport, DuplexStream) {
        let (client, server) = tokio::io::duplex(1 << 20);
        let opts = Opts {
            deflate,
            ping: false,
            max,
        };
        (serve(server, opts), client)
    }

    /// Expects the server to fail the connection with `code` and report it.
    async fn expect_fail(t: &mut WsTransport, c: &mut DuplexStream, code: u16) {
        let (b0, p) = sframe(c).await;
        assert_eq!(b0, 0x88);
        assert_eq!(p, code.to_be_bytes());
        let closed = Some(Inbound::Closed(code, String::new()));
        assert_eq!(t.inbound.recv().await, closed);
        let mut rest = Vec::new();
        let _ = c.read_to_end(&mut rest).await;
        assert!(rest.is_empty());
    }

    #[test]
    fn messages_pings_and_the_close_echo() {
        rt().block_on(async {
            let (mut t, mut c) = start(None, MAX_PAYLOAD);
            c.write_all(&cframe(0x81, b"hello")).await.unwrap();
            assert_eq!(t.inbound.recv().await, Some(Inbound::Text("hello".into())));
            // A fragmented binary message with a ping in the middle.
            c.write_all(&cframe(0x02, b"ab")).await.unwrap();
            c.write_all(&cframe(0x89, b"p")).await.unwrap();
            c.write_all(&cframe(0x80, b"cd")).await.unwrap();
            assert_eq!(sframe(&mut c).await, (0x8a, b"p".to_vec()));
            let bin = Some(Inbound::Binary(b"abcd".to_vec()));
            assert_eq!(t.inbound.recv().await, bin);
            // Sends, then the peer's close is echoed and reported.
            assert!(t.out.text(Bytes::from_static(b"{\"x\":1}")));
            assert!(t.out.binary(Bytes::from_static(&[1, 2, 3])));
            assert_eq!(sframe(&mut c).await, (0x81, b"{\"x\":1}".to_vec()));
            assert_eq!(sframe(&mut c).await, (0x82, vec![1, 2, 3]));
            let bye = cframe(0x88, &close_payload(4000, "bye"));
            c.write_all(&bye).await.unwrap();
            assert_eq!(sframe(&mut c).await, (0x88, close_payload(4000, "bye")));
            let closed = Some(Inbound::Closed(4000, "bye".into()));
            assert_eq!(t.inbound.recv().await, closed);
            assert_eq!(t.inbound.recv().await, None);
            assert!(!t.out.is_open());
            assert!(!t.out.text(Bytes::from_static(b"late")));
            let mut rest = Vec::new();
            let _ = c.read_to_end(&mut rest).await;
            assert!(rest.is_empty());
        });
    }

    #[test]
    fn our_close_waits_for_the_peer() {
        rt().block_on(async {
            let (mut t, mut c) = start(None, MAX_PAYLOAD);
            t.out.close(4401, "unauthorized");
            assert!(!t.out.is_open());
            t.out.close(1000, "second close is ignored");
            let unauthorized = (0x88, close_payload(4401, "unauthorized"));
            assert_eq!(sframe(&mut c).await, unauthorized);
            c.write_all(&cframe(0x88, &[])).await.unwrap();
            let closed = Some(Inbound::Closed(1005, String::new()));
            assert_eq!(t.inbound.recv().await, closed);
        });
    }

    #[test]
    fn terminate_reports_1006() {
        rt().block_on(async {
            let (mut t, _c) = start(None, MAX_PAYLOAD);
            t.out.terminate();
            let closed = Some(Inbound::Closed(1006, String::new()));
            assert_eq!(t.inbound.recv().await, closed);
            assert!(t.out.is_closed());
        });
    }

    /// A socket without the ping whose peer goes away without a close frame: before, its writer
    /// waited forever and kept the connection, its buffers and its deflate state.
    #[test]
    fn a_peer_gone_without_a_close_ends_the_socket() {
        let limit = Duration::from_secs(5);
        // The peer ends its side (ws socketOnEnd): what is queued is written, then the end.
        rt().block_on(async {
            let (mut t, mut c) = start(Some(Params::default()), MAX_PAYLOAD);
            assert!(t.out.text(Bytes::from_static(b"queued")));
            c.shutdown().await.unwrap();
            let closed = Some(Inbound::Closed(1006, String::new()));
            assert_eq!(t.inbound.recv().await, closed);
            assert!(!t.out.text(Bytes::from_static(b"late")));
            let mut rest = Vec::new();
            let read = tokio::time::timeout(limit, c.read_to_end(&mut rest)).await;
            assert!(read.expect("the socket ends").is_ok());
            assert_eq!(rest, b"\x81\x06queued");
        });
        // The transport fails (it ends inside a frame: a read error, ws socketOnError): the
        // socket is destroyed, so the writer ends too (the kill signal is sent).
        rt().block_on(async {
            let (mut t, mut c) = start(None, MAX_PAYLOAD);
            let mut kill = t.out.kill_signal();
            c.write_all(&[0x81]).await.unwrap();
            drop(c);
            let closed = Some(Inbound::Closed(1006, String::new()));
            assert_eq!(t.inbound.recv().await, closed);
            let ended = tokio::time::timeout(limit, killed(&mut kill)).await;
            assert!(ended.is_ok(), "the writer ended");
            assert!(t.out.is_closed());
        });
    }

    /// A frame over the limit (ws `receiverOnError`): our 1009 goes out and what the peer still
    /// sends is read and dropped until it ends. Before, the socket was closed with that input
    /// unread, the OS reset the connection and the peer lost our close frame (it saw 1006).
    #[test]
    fn a_failed_socket_drains_what_the_peer_still_sends() {
        let limit = Duration::from_secs(10);
        // Over TCP, where a close with unread input is a reset: the peer announces a text frame of
        // MAX_PAYLOAD + 1 bytes and sends 4 MiB of it, then ends its side.
        rt().block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let client = TcpStream::connect(addr).await.unwrap();
            let (server, _) = listener.accept().await.unwrap();
            let opts = Opts {
                deflate: None,
                ping: false,
                max: MAX_PAYLOAD,
            };
            let mut t = serve(server, opts);
            let (mut rd, mut wr) = client.into_split();
            let mut head = vec![0x81, 0x80 | 127];
            head.extend_from_slice(&(MAX_PAYLOAD as u64 + 1).to_be_bytes());
            head.extend_from_slice(&MASK);
            let sending = tokio::spawn(async move {
                wr.write_all(&head).await?;
                let chunk = vec![b'x'; 64 * 1024];
                for _ in 0..64 {
                    wr.write_all(&chunk).await?;
                }
                wr.shutdown().await
            });
            let mut got = Vec::new();
            let read = tokio::time::timeout(limit, rd.read_to_end(&mut got)).await;
            assert!(read.expect("our side ends").is_ok(), "no reset");
            assert_eq!(got, [0x88, 0x02, 0x03, 0xf1], "our close frame, 1009");
            let closed = Some(Inbound::Closed(1009, String::new()));
            assert_eq!(t.inbound.recv().await, closed);
            let sent = tokio::time::timeout(limit, sending).await;
            let sent = sent.expect("the peer sent it all").unwrap();
            assert!(sent.is_ok(), "every byte was taken, no reset");
            // The peer ended its side: the socket is gone, well before the close timeout.
            let gone = tokio::time::timeout(limit, t.inbound.recv()).await;
            assert_eq!(gone.expect("the socket ends"), None);
        });
        // More than the pipe holds is drained too; terminate() during the drain destroys the
        // socket at once.
        rt().block_on(async {
            let (mut t, mut c) = start(None, 10);
            c.write_all(&cframe(0x81, b"12345678901")).await.unwrap();
            let fail = (0x88, 1009u16.to_be_bytes().to_vec());
            assert_eq!(sframe(&mut c).await, fail);
            let closed = Some(Inbound::Closed(1009, String::new()));
            assert_eq!(t.inbound.recv().await, closed);
            let more = vec![0u8; 2 << 20];
            let wrote = tokio::time::timeout(limit, c.write_all(&more)).await;
            assert!(wrote.expect("drained").is_ok());
            t.out.terminate();
            let gone = tokio::time::timeout(limit, t.inbound.recv()).await;
            assert_eq!(gone.expect("the socket ends"), None);
            assert!(c.write_all(b"late").await.is_err(), "the socket is gone");
            let mut rest = Vec::new();
            assert!(c.read_to_end(&mut rest).await.is_ok());
            assert!(rest.is_empty());
        });
    }

    /// Many compressed messages each way with context takeover (Autobahn 12.1.x): every one
    /// round-trips and nothing waits in the queue once it was written.
    #[test]
    fn deflated_echoes_with_context_takeover_stay_bounded() {
        rt().block_on(async {
            let (mut t, mut c) = start(Some(Params::default()), MAX_PAYLOAD);
            let mut def = Deflater::new(false);
            let mut inf = Inflater::new(false);
            // 200 messages keep the debug build quick; each one checks the same bounds.
            for i in 0..200 {
                let text = format!("{i:04} {}", "{\"line\":\"terminal output\"} ".repeat(600));
                let packed = def.compress(text.as_bytes()).unwrap();
                c.write_all(&cframe(0xc1, &packed)).await.unwrap();
                let Some(Inbound::Text(got)) = t.inbound.recv().await else {
                    panic!("message {i} not received");
                };
                assert_eq!(got, text);
                // The inflate buffer grows by doubling from its first guess, never past that.
                let room = got.capacity();
                assert!(
                    room <= 2 * got.len() + 1024,
                    "message {i}: {room} for {}",
                    got.len()
                );
                assert!(t.out.text(Bytes::from(got)));
                let (b0, p) = sframe(&mut c).await;
                assert_eq!(b0, 0xc1);
                assert!(p.len() < text.len() / 4, "message {i} compressed");
                let back = inf.inflate(&p, MAX_PAYLOAD).unwrap();
                assert_eq!(back, text.as_bytes());
                assert_eq!(t.out.buffered(), 0);
            }
        });
    }

    #[test]
    fn protocol_failures_close_with_their_code() {
        let cases: [(Vec<u8>, u16); 9] = [
            // Not masked.
            ([0x81, 0x01, b'a'].to_vec(), 1002),
            // RSV2, a reserved opcode, RSV1 without deflate.
            (cframe(0xa1, b"a"), 1002),
            (cframe(0x83, b"a"), 1002),
            (cframe(0xc1, b"a"), 1002),
            // A continuation with nothing to continue, a fragmented ping.
            (cframe(0x80, b"a"), 1002),
            (cframe(0x09, b"a"), 1002),
            // Bad UTF-8, a close code that may not be sent, a 1-byte close.
            (cframe(0x81, &[0xff, 0xfe]), 1007),
            (cframe(0x88, &close_payload(1005, "")), 1002),
            (cframe(0x88, &[3]), 1002),
        ];
        for (bytes, code) in cases {
            rt().block_on(async {
                let (mut t, mut c) = start(None, MAX_PAYLOAD);
                c.write_all(&bytes).await.unwrap();
                expect_fail(&mut t, &mut c, code).await;
            });
        }
    }

    #[test]
    fn messages_over_the_limit_close_1009() {
        rt().block_on(async {
            let (mut t, mut c) = start(None, 10);
            c.write_all(&cframe(0x01, b"123456")).await.unwrap();
            c.write_all(&cframe(0x80, b"78901")).await.unwrap();
            expect_fail(&mut t, &mut c, 1009).await;
        });
        rt().block_on(async {
            let (mut t, mut c) = start(Some(Params::default()), 1000);
            let packed = Deflater::new(false).compress(&[b'x'; 5000]).unwrap();
            c.write_all(&cframe(0xc1, &packed)).await.unwrap();
            expect_fail(&mut t, &mut c, 1009).await;
        });
    }

    #[test]
    fn deflate_both_ways() {
        rt().block_on(async {
            let (mut t, mut c) = start(Some(Params::default()), MAX_PAYLOAD);
            let text = "a terminal line that repeats. ".repeat(100);
            let mut def = Deflater::new(false);
            let packed = def.compress(text.as_bytes()).unwrap();
            // Compressed in two fragments: RSV1 on the first only.
            let (a, b) = packed.split_at(packed.len() / 2);
            c.write_all(&cframe(0x41, a)).await.unwrap();
            c.write_all(&cframe(0x80, b)).await.unwrap();
            assert_eq!(t.inbound.recv().await, Some(Inbound::Text(text.clone())));
            // Short texts and binaries go uncompressed; long texts compressed.
            assert!(t.out.text(Bytes::from_static(b"short")));
            assert!(t.out.binary(Bytes::from(text.clone().into_bytes())));
            assert!(t.out.text(Bytes::from(text.clone().into_bytes())));
            assert_eq!(sframe(&mut c).await, (0x81, b"short".to_vec()));
            assert_eq!(sframe(&mut c).await, (0x82, text.clone().into_bytes()));
            let (b0, p) = sframe(&mut c).await;
            assert_eq!(b0, 0xc1);
            let back = Inflater::new(false).inflate(&p, MAX_PAYLOAD).unwrap();
            assert_eq!(back, text.as_bytes());
            // A corrupt compressed message: 1007.
            let corrupt = cframe(0xc1, &[0xff, 0xff, 0xff]);
            c.write_all(&corrupt).await.unwrap();
            expect_fail(&mut t, &mut c, 1007).await;
        });
    }

    #[test]
    fn close_codes() {
        for ok in [1000, 1001, 1003, 1007, 1011, 1014, 3000, 4999] {
            assert!(valid_close_code(ok), "{ok}");
        }
        for bad in [0, 999, 1004, 1005, 1006, 1015, 1016, 2000, 2999, 5000] {
            assert!(!valid_close_code(bad), "{bad}");
        }
    }

    fn headers(list: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in list {
            h.append(*k, http::HeaderValue::from_static(v));
        }
        h
    }

    #[test]
    fn handshake_checks_in_ws_order() {
        let good: [(&'static str, &'static str); 3] = [
            ("upgrade", "websocket"),
            ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
            ("sec-websocket-version", "13"),
        ];
        let a = check_upgrade(&Method::GET, &headers(&good), true).unwrap();
        assert_eq!(a.accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        assert_eq!((a.protocol, a.deflate), (None, None));
        fn msg(m: Method, h: &[(&'static str, &'static str)]) -> &'static str {
            let refused = check_upgrade(&m, &headers(h), true);
            refused.map(|_| ()).unwrap_err().message
        }
        assert_eq!(msg(Method::POST, &good), "Invalid HTTP method");
        let mut bad = good;
        bad[0].1 = "h2c";
        assert_eq!(msg(Method::GET, &bad), "Invalid Upgrade header");
        let mut bad = good;
        bad[1].1 = "dGhlIHNhbXBsZSBub25jZQ=";
        let want = "Missing or invalid Sec-WebSocket-Key header";
        assert_eq!(msg(Method::GET, &bad), want);
        let mut bad = good;
        bad[2].1 = "12";
        let r = check_upgrade(&Method::GET, &headers(&bad), true).unwrap_err();
        assert_eq!((r.status, r.version), (400, true));
        bad[2].1 = "8";
        assert!(check_upgrade(&Method::GET, &headers(&bad), true).is_ok());
        let mut more = good.to_vec();
        more.push(("sec-websocket-protocol", "termpocket, other"));
        more.push((
            "sec-websocket-extensions",
            "permessage-deflate; client_max_window_bits",
        ));
        let a = check_upgrade(&Method::GET, &headers(&more), true).unwrap();
        assert_eq!(a.protocol.as_deref(), Some("termpocket"));
        assert_eq!(a.deflate, Some(Params::default()));
        let a = check_upgrade(&Method::GET, &headers(&more), false).unwrap();
        assert_eq!(a.deflate, None);
        more.push(("sec-websocket-protocol", "termpocket"));
        let want = "Invalid Sec-WebSocket-Protocol header";
        assert_eq!(msg(Method::GET, &more), want);
        assert!(is_upgrade(&headers(&[
            ("connection", "keep-alive, Upgrade"),
            good[0]
        ])));
        assert!(!is_upgrade(&headers(&[
            ("connection", "keep-alive"),
            good[0]
        ])));
    }
}
