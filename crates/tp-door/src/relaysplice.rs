//! A relayed session in M6 (m67 §4.3, relayClient.js:395-456): the relay's data socket spliced to
//! a local socket on Node's `/ws`. Text stays text and binary stays binary; frames wait until the
//! other leg is open (above 8 MiB the source is closed `1009 "peer not ready"`); a destination
//! with more than 8 MiB queued pauses its source (checked every 50 ms, resumed below 1 MiB); a
//! close on one leg closes the other with the same code (1000 unless 1000 or 3000–4999) and
//! reason.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::{self, Message};
use url::Url;

use crate::log::Log;
use crate::relay::RelayOpen;
use crate::tls::{self, WsClient};
use crate::util::{cut_bytes, js_slice};

const HIGH_WATER: usize = 8 * 1024 * 1024;
const LOW_WATER: usize = 1024 * 1024;
const MAX_QUEUED_BYTES: usize = 8 * 1024 * 1024;
const PAUSE_POLL: Duration = Duration::from_millis(50);
/// After one leg ended, how long the other may take to finish its close handshake.
const CLOSE_GRACE: Duration = Duration::from_secs(5);
const LOCAL_HANDSHAKE: Duration = Duration::from_secs(15);
/// A close reason is at most 123 bytes (RFC 6455 §5.5).
const MAX_REASON: usize = 123;

/// How a leg ended: its close code (1005 without one, 1006 without a close frame) and reason.
type End = (u16, String);

enum Cmd {
    Msg(Message),
    Close(u16, String),
}

/// The sending side of one leg: its writer task's queue and `bufferedAmount`.
#[derive(Clone)]
struct Leg {
    tx: mpsc::UnboundedSender<Cmd>,
    queued: Arc<AtomicUsize>,
    open: Arc<AtomicBool>,
}

impl Leg {
    fn new() -> (Leg, mpsc::UnboundedReceiver<Cmd>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let leg = Leg {
            tx,
            queued: Arc::new(AtomicUsize::new(0)),
            open: Arc::new(AtomicBool::new(false)),
        };
        (leg, rx)
    }

    fn send(&self, m: Message) {
        let n = size(&m);
        self.queued.fetch_add(n, Ordering::SeqCst);
        if self.tx.send(Cmd::Msg(m)).is_err() {
            self.queued.fetch_sub(n, Ordering::SeqCst);
        }
    }

    fn close(&self, code: u16, reason: &str) {
        let reason = cut_bytes(reason, MAX_REASON).to_string();
        let _ = self.tx.send(Cmd::Close(code, reason));
    }

    fn is_open(&self) -> bool {
        self.open.load(Ordering::SeqCst)
    }

    fn queued(&self) -> usize {
        self.queued.load(Ordering::SeqCst)
    }
}

fn size(m: &Message) -> usize {
    match m {
        Message::Text(t) => t.as_str().len(),
        Message::Binary(b) => b.len(),
        _ => 0,
    }
}

/// The close code the other leg gets (relayClient.js:410-418; the M7 relay bridge too).
pub(crate) fn peer_code(code: u16) -> u16 {
    if code == 1000 || (3000..=4999).contains(&code) {
        code
    } else {
        1000
    }
}

/// Splices `relay` (the open data socket) to a new local socket on `ws://127.0.0.1:<port>/ws`.
/// Returns at once; the session finishes (`open.session.finish()`) when both legs are gone.
pub(crate) fn splice_local(
    open: RelayOpen,
    relay: WsClient,
    port: u16,
    tls_cfg: Arc<rustls::ClientConfig>,
    log: Log,
) {
    tokio::spawn(async move {
        let session = open.session.clone();
        run(open, relay, port, tls_cfg, log).await;
        session.finish();
    });
}

async fn connect_local(
    open: &RelayOpen,
    port: u16,
    tls_cfg: &Arc<rustls::ClientConfig>,
) -> Result<WsClient, String> {
    let url = Url::parse(&format!("ws://127.0.0.1:{port}/ws")).map_err(|e| e.to_string())?;
    let mut headers = vec![
        ("Host", open.public_host.clone()),
        ("X-Forwarded-For", open.ip.clone()),
        ("X-TermPocket-Via", "relay".to_string()),
    ];
    if let Some(origin) = &open.origin {
        headers.push(("Origin", origin.clone()));
    }
    let req = tls::ws_request(&url, &headers)?;
    tls::connect_ws(&url, req, tls_cfg, LOCAL_HANDSHAKE).await
}

async fn run(
    open: RelayOpen,
    relay: WsClient,
    port: u16,
    tls_cfg: Arc<rustls::ClientConfig>,
    log: Log,
) {
    let id6 = js_slice(&open.id, 6).to_string();
    let (r_sink, r_stream) = relay.split();
    let (relay_leg, r_rx) = Leg::new();
    relay_leg.open.store(true, Ordering::SeqCst);
    let (local_leg, l_rx) = Leg::new();
    let (r_end_tx, mut r_end) = oneshot::channel::<End>();
    let mut tasks: Vec<JoinHandle<()>> = vec![
        tokio::spawn(write_leg(r_sink, r_rx, relay_leg.clone())),
        tokio::spawn(pump(
            r_stream,
            relay_leg.clone(),
            local_leg.clone(),
            r_end_tx,
            log.clone(),
            format!("relay data socket {id6}"),
        )),
    ];
    // None: the relay leg ended while the local one was still connecting (dropping the attempt
    // aborts it), or the session was cancelled.
    let first = tokio::select! {
        r = connect_local(&open, port, &tls_cfg) => Some(r),
        _ = &mut r_end => None,
        _ = open.session.cancelled() => {
            relay_leg.close(1000, "");
            None
        }
    };
    let local = match first {
        Some(Ok(ws)) => ws,
        Some(Err(e)) => {
            log.warn(&format!("local socket for relay client {id6}: {e}"));
            relay_leg.close(1000, "");
            drop((relay_leg, local_leg));
            grace(tasks).await;
            return;
        }
        None => {
            drop((relay_leg, local_leg));
            grace(tasks).await;
            return;
        }
    };
    let (l_sink, l_stream) = local.split();
    tasks.push(tokio::spawn(write_leg(l_sink, l_rx, local_leg.clone())));
    local_leg.open.store(true, Ordering::SeqCst);
    let (l_end_tx, mut l_end) = oneshot::channel::<End>();
    tasks.push(tokio::spawn(pump(
        l_stream,
        local_leg.clone(),
        relay_leg.clone(),
        l_end_tx,
        log,
        format!("local socket for relay client {id6}"),
    )));
    tokio::select! {
        end = &mut r_end => {
            let (code, reason) = end.unwrap_or((1006, String::new()));
            local_leg.close(peer_code(code), &reason);
        }
        end = &mut l_end => {
            let (code, reason) = end.unwrap_or((1006, String::new()));
            relay_leg.close(peer_code(code), &reason);
        }
        _ = open.session.cancelled() => {
            relay_leg.close(1000, "");
            local_leg.close(1000, "");
        }
    }
    drop((relay_leg, local_leg));
    grace(tasks).await;
}

/// Waits for the legs' tasks to end (close handshakes), at most [`CLOSE_GRACE`] in all.
async fn grace(tasks: Vec<JoinHandle<()>>) {
    let deadline = tokio::time::Instant::now() + CLOSE_GRACE;
    for mut task in tasks {
        if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
            task.abort();
        }
    }
}

/// The writer of one leg: frames in order, then the close frame.
async fn write_leg(
    mut sink: SplitSink<WsClient, Message>,
    mut rx: mpsc::UnboundedReceiver<Cmd>,
    leg: Leg,
) {
    let queued = Arc::clone(&leg.queued);
    let open = Arc::clone(&leg.open);
    // The writer must not keep its own queue alive.
    drop(leg);
    while let Some(cmd) = rx.recv().await {
        match cmd {
            Cmd::Msg(m) => {
                let n = size(&m);
                let sent = sink.send(m).await;
                queued.fetch_sub(n, Ordering::SeqCst);
                if sent.is_err() {
                    break;
                }
            }
            Cmd::Close(code, reason) => {
                let frame = CloseFrame {
                    code: CloseCode::from(code),
                    reason: reason.into(),
                };
                let _ = sink.send(Message::Close(Some(frame))).await;
                break;
            }
        }
    }
    open.store(false, Ordering::SeqCst);
}

fn quiet_error(e: &tungstenite::Error) -> bool {
    matches!(
        e,
        tungstenite::Error::ConnectionClosed
            | tungstenite::Error::AlreadyClosed
            | tungstenite::Error::Io(_)
    )
}

/// Reads `src` into `dst` (with the queue and pause rules); says once how `src` ended, then keeps
/// reading so the close handshake completes.
async fn pump(
    mut src: SplitStream<WsClient>,
    src_leg: Leg,
    dst: Leg,
    ended: oneshot::Sender<End>,
    log: Log,
    what: String,
) {
    let mut ended = Some(ended);
    let mut queued_before_open = 0usize;
    while let Some(frame) = src.next().await {
        let msg = match frame {
            Ok(Message::Close(f)) => {
                let end = f.map_or((1005, String::new()), |f| {
                    (u16::from(f.code), f.reason.as_str().to_string())
                });
                if let Some(tx) = ended.take() {
                    let _ = tx.send(end);
                }
                continue;
            }
            Ok(m @ (Message::Text(_) | Message::Binary(_))) => m,
            Ok(_) => continue,
            Err(e) => {
                if !quiet_error(&e) {
                    log.warn(&format!("{what}: {e}"));
                }
                break;
            }
        };
        if ended.is_none() {
            continue;
        }
        if !dst.is_open() {
            queued_before_open += size(&msg);
            if queued_before_open > MAX_QUEUED_BYTES {
                src_leg.close(1009, "peer not ready");
                continue;
            }
            dst.send(msg);
            continue;
        }
        dst.send(msg);
        if dst.queued() > HIGH_WATER {
            while dst.is_open() && dst.queued() >= LOW_WATER {
                tokio::time::sleep(PAUSE_POLL).await;
            }
        }
    }
    if let Some(tx) = ended.take() {
        let _ = tx.send((1006, String::new()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::SessionCtl;
    use std::sync::Mutex;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn quiet_log() -> Log {
        Log::with_debug(Arc::new(|_: &str| {}), false)
    }

    /// A connected (phone side, relay leg) pair.
    type Phone = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    async fn relay_pair() -> (Phone, WsClient) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(tcp).await.unwrap()
        });
        let url = Url::parse(&format!("ws://127.0.0.1:{port}/agent/data?id=x")).unwrap();
        let req = tls::ws_request(&url, &[]).unwrap();
        let cfg = tls::client_config(None).unwrap();
        let leg = tls::connect_ws(&url, req, &cfg, Duration::from_secs(5))
            .await
            .unwrap();
        (accept.await.unwrap(), leg)
    }

    fn open(id: &str, done: Arc<Mutex<bool>>) -> RelayOpen {
        let session = SessionCtl::new(id, Box::new(move || *done.lock().unwrap() = true));
        RelayOpen {
            id: id.to_string(),
            ip: "203.0.113.9".to_string(),
            origin: Some("https://pc.example.com".to_string()),
            ua: None,
            public_host: "pc.example.com".to_string(),
            session,
        }
    }

    #[test]
    fn frames_and_the_close_reason_cross() {
        rt().block_on(async {
            let local = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = local.local_addr().unwrap().port();
            let headers = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
            let seen = Arc::clone(&headers);
            let engine = tokio::spawn(async move {
                let (tcp, _) = local.accept().await.unwrap();
                let cb = move |req: &Request, res: Response| -> Result<Response, ErrorResponse> {
                    for (k, v) in req.headers() {
                        let v = v.to_str().unwrap_or_default().to_string();
                        seen.lock().unwrap().push((k.as_str().to_string(), v));
                    }
                    Ok(res)
                };
                let mut ws = tokio_tungstenite::accept_hdr_async(tcp, cb).await.unwrap();
                let first = ws.next().await.unwrap().unwrap();
                assert_eq!(first, Message::text("hello"));
                ws.send(Message::binary(vec![1u8, 2, 3])).await.unwrap();
                let frame = CloseFrame {
                    code: CloseCode::from(4401),
                    reason: "legacy pairing turned off".into(),
                };
                ws.send(Message::Close(Some(frame))).await.unwrap();
                while ws.next().await.is_some() {}
            });
            let (mut phone, leg) = relay_pair().await;
            let done = Arc::new(Mutex::new(false));
            let cfg = tls::client_config(None).unwrap();
            splice_local(
                open("abcdefgh", Arc::clone(&done)),
                leg,
                port,
                cfg,
                quiet_log(),
            );
            // Sent before the local leg is open: queued, then delivered in order.
            phone.send(Message::text("hello")).await.unwrap();
            let got = phone.next().await.unwrap().unwrap();
            assert_eq!(got, Message::binary(vec![1u8, 2, 3]));
            let close = phone.next().await.unwrap().unwrap();
            let Message::Close(Some(frame)) = close else {
                panic!("expected a close frame, got {close:?}");
            };
            assert_eq!(u16::from(frame.code), 4401);
            assert_eq!(frame.reason.as_str(), "legacy pairing turned off");
            while phone.next().await.is_some() {}
            drop(phone);
            engine.await.unwrap();
            for _ in 0..200 {
                if *done.lock().unwrap() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(*done.lock().unwrap(), "the session finished");
            let headers = headers.lock().unwrap().clone();
            let get = |k: &str| headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
            assert_eq!(get("host").as_deref(), Some("pc.example.com"));
            assert_eq!(get("x-forwarded-for").as_deref(), Some("203.0.113.9"));
            assert_eq!(get("x-termpocket-via").as_deref(), Some("relay"));
            assert_eq!(get("origin").as_deref(), Some("https://pc.example.com"));
            assert_eq!(get("sec-websocket-extensions"), None);
        });
    }

    #[test]
    fn a_failed_local_leg_closes_the_relay_leg() {
        rt().block_on(async {
            let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = closed.local_addr().unwrap().port();
            drop(closed);
            let (mut phone, leg) = relay_pair().await;
            let done = Arc::new(Mutex::new(false));
            let lines = Arc::new(Mutex::new(Vec::<String>::new()));
            let seen = Arc::clone(&lines);
            let sink = move |l: &str| seen.lock().unwrap().push(l.to_string());
            let log = Log::with_debug(Arc::new(sink), false);
            let cfg = tls::client_config(None).unwrap();
            splice_local(open("zyxwvuts", Arc::clone(&done)), leg, port, cfg, log);
            let close = phone.next().await.unwrap().unwrap();
            let Message::Close(Some(frame)) = close else {
                panic!("expected a close frame, got {close:?}");
            };
            assert_eq!(u16::from(frame.code), 1000);
            while phone.next().await.is_some() {}
            drop(phone);
            for _ in 0..200 {
                if *done.lock().unwrap() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(*done.lock().unwrap());
            let lines = lines.lock().unwrap().clone();
            assert!(lines
                .iter()
                .any(|l| l.contains("local socket for relay client zyxwvu: ")));
        });
    }

    #[test]
    fn close_codes_map_as_node() {
        assert_eq!(peer_code(1000), 1000);
        assert_eq!(peer_code(4401), 4401);
        assert_eq!(peer_code(3000), 3000);
        assert_eq!(peer_code(1001), 1000);
        assert_eq!(peer_code(1006), 1000);
        assert_eq!(peer_code(5000), 1000);
        let long = "é".repeat(100);
        assert_eq!(cut_bytes(&long, MAX_REASON).len(), 122);
    }
}
