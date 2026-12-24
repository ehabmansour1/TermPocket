//! A relayed client in M7 (m67 §6.15, D11): the relay's data socket becomes a `/ws` socket of
//! the front door without a local leg. The synthetic upgrade request of the M6 splice (Host = the
//! relay's public host, `X-Forwarded-For` = the client's IP, `X-TermPocket-Via: relay`, its
//! Origin; peer 127.0.0.1) goes through the same Host and Origin checks; a refusal closes the
//! relay leg 1000 with no reason (what the splice did when its local leg failed to open). Then
//! the gate runs on a transport whose wire is the relay leg (a tungstenite client stream): no
//! deflate, no liveness ping, 16 MiB per message (above: the `/ws` side closes 1009, the relay
//! gets 1000). Close codes go to the relay by the splice rule ([`peer_code`]: 1000 or 3000-4999
//! kept, else 1000), reasons kept.

use std::time::Duration;

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use http::header::HeaderValue;
use http::HeaderMap;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;

use crate::conn::ConnHandle;
use crate::gate::{self, Kind};
use crate::http::{upgrade_allowed, FrontDoor};
use crate::log::Log;
use crate::peer::PeerInfo;
use crate::relay::{RelayOpen, SessionCtl};
use crate::tls::WsClient;
use crate::util::{cut_bytes, js_slice};
use crate::wscodec::{self, killed, Inbound, Out, OutQueue, PipeEnd, MAX_PAYLOAD};

/// After our close went out, how long the relay may take to answer it.
const CLOSE_GRACE: Duration = Duration::from_secs(5);
/// A close reason is at most 123 bytes (RFC 6455 §5.5).
const MAX_REASON: usize = 123;

type Sink = SplitSink<WsClient, Message>;
type Stream = SplitStream<WsClient>;
type OutRx = tokio::sync::mpsc::UnboundedReceiver<Out>;

/// The close code the relay gets (relayClient.js:410-418, the M6 splice rule).
fn peer_code(code: u16) -> u16 {
    if code == 1000 || (3000..=4999).contains(&code) {
        code
    } else {
        1000
    }
}

/// The synthetic request headers of a relayed client (D11).
fn relay_headers(open: &RelayOpen, public_host: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    let mut put = |name: &'static str, value: &str| {
        if let Ok(v) = HeaderValue::from_str(value) {
            h.insert(name, v);
        }
    };
    put("host", public_host);
    put("x-forwarded-for", &open.ip);
    put("x-termpocket-via", "relay");
    if let Some(origin) = &open.origin {
        put("origin", origin);
    }
    h
}

/// `RelaySink::on_open` in M7: the relay leg becomes a `/ws` socket. The session finishes when
/// the leg is gone.
pub(crate) fn relaybridge_accept(
    fd: &FrontDoor,
    leg: WsClient,
    open: RelayOpen,
    public_host: &str,
) {
    let front = std::sync::Arc::clone(fd.front());
    let headers = relay_headers(&open, public_host);
    let peer = PeerInfo::classify("127.0.0.1", &headers);
    let session = open.session.clone();
    if upgrade_allowed(&front, &peer, &headers, "/ws").is_err() {
        tokio::spawn(async move {
            refuse(leg).await;
            session.finish();
        });
        return;
    }
    let (transport, end) = wscodec::pipe();
    let label = format!("phone:{}", peer.remote_ip);
    let conn = ConnHandle::start(transport, &label, front.log.clone());
    let id6 = js_slice(session.id(), 6).to_string();
    let log = front.log.clone();
    tokio::spawn(async move {
        run(leg, end, &session, &id6, &log).await;
        session.finish();
    });
    gate::on_socket(&front, conn, peer, Kind::Phone);
}

/// An upgrade refusal: close 1000 with no reason, then wait for the relay's answer a moment.
async fn refuse(leg: WsClient) {
    let (mut sink, mut stream) = leg.split();
    let frame = CloseFrame {
        code: CloseCode::from(1000),
        reason: "".into(),
    };
    let _ = sink.send(Message::Close(Some(frame))).await;
    let drain = async { while stream.next().await.is_some() {} };
    let _ = tokio::time::timeout(CLOSE_GRACE, drain).await;
}

/// Runs both directions until the leg is gone.
async fn run(leg: WsClient, end: PipeEnd, session: &SessionCtl, id6: &str, log: &Log) {
    let (sink, stream) = leg.split();
    let PipeEnd { rx, inbound, queue } = end;
    let mut writer = tokio::spawn(write_leg(sink, rx, queue.clone()));
    let (code, reason) = read_leg(stream, &inbound, &queue, session).await;
    // The leg is gone: what is still queued cannot be sent any more.
    queue.terminate();
    let waited = tokio::time::timeout(CLOSE_GRACE, &mut writer).await;
    if waited.is_err() {
        writer.abort();
    }
    queue.mark_closed();
    let _ = inbound.send(Inbound::Closed(code, reason)).await;
    if code == 1006 {
        log.debug(&format!("relay client {id6}: the relay leg ended"));
    }
}

/// A close frame's code and reason (1005 and "" for a close without a code).
fn close_of(f: Option<CloseFrame>) -> (u16, String) {
    match f {
        Some(f) => (u16::from(f.code), f.reason.as_str().to_string()),
        None => (1005, String::new()),
    }
}

/// Relay → `/ws`: messages in order; ends with the relay's close (or 1006, or 1009 for an
/// oversized message).
async fn read_leg(
    mut stream: Stream,
    inbound: &tokio::sync::mpsc::Sender<Inbound>,
    queue: &OutQueue,
    session: &SessionCtl,
) -> (u16, String) {
    let mut kill = queue.kill_signal();
    let mut end: Option<(u16, String)> = None;
    let mut cancelled = false;
    loop {
        let item = tokio::select! {
            biased;
            _ = killed(&mut kill) => return end.unwrap_or((1006, String::new())),
            _ = session.cancelled(), if !cancelled => {
                cancelled = true;
                queue.close(1000, "");
                continue;
            }
            m = stream.next() => m,
        };
        let msg = match item {
            Some(Ok(m)) => m,
            Some(Err(_)) | None => return end.unwrap_or((1006, String::new())),
        };
        if end.is_some() {
            continue;
        }
        let data = match msg {
            Message::Text(t) => Inbound::Text(t.as_str().to_string()),
            Message::Binary(b) => Inbound::Binary(b.to_vec()),
            Message::Close(f) => {
                queue.mark_closing();
                end = Some(close_of(f));
                continue;
            }
            _ => continue,
        };
        let size = match &data {
            Inbound::Text(t) => t.len(),
            Inbound::Binary(b) => b.len(),
            Inbound::Closed(..) => 0,
        };
        if size > MAX_PAYLOAD {
            end = Some((1009, String::new()));
            queue.close(1009, "");
            continue;
        }
        if inbound.send(data).await.is_err() {
            return end.unwrap_or((1006, String::new()));
        }
    }
}

/// `/ws` → relay: messages in order, then our close (code by the splice rule).
async fn write_leg(mut sink: Sink, mut rx: OutRx, queue: OutQueue) {
    let mut kill = queue.kill_signal();
    loop {
        let out = tokio::select! {
            biased;
            _ = killed(&mut kill) => return,
            o = rx.recv() => o,
        };
        let Some(out) = out else {
            return;
        };
        let (msg, n) = match out {
            Out::Text(b) => {
                let n = b.len();
                match String::from_utf8(b.to_vec()) {
                    Ok(s) => (Message::text(s), n),
                    Err(_) => {
                        queue.sent(n);
                        continue;
                    }
                }
            }
            Out::Binary(b) => {
                let n = b.len();
                (Message::binary(b), n)
            }
            Out::Close(code, reason) => {
                let frame = CloseFrame {
                    code: CloseCode::from(peer_code(code)),
                    reason: cut_bytes(&reason, MAX_REASON).to_string().into(),
                };
                let _ = sink.send(Message::Close(Some(frame))).await;
                // The relay has CLOSE_GRACE to answer; then the leg is dropped.
                tokio::select! {
                    _ = tokio::time::sleep(CLOSE_GRACE) => queue.terminate(),
                    _ = killed(&mut kill) => {}
                }
                return;
            }
            Out::Pong(_) | Out::PeerClose(_) | Out::Fail(_) | Out::End => continue,
        };
        let sent = sink.send(msg).await;
        queue.sent(n);
        if sent.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_headers_classify_as_relay() {
        let open = RelayOpen {
            id: "abcdef123".to_string(),
            ip: "203.0.113.9".to_string(),
            origin: Some("https://pc.example.com".to_string()),
            ua: None,
            public_host: "pc.example.com".to_string(),
            session: SessionCtl::new("abcdef123", Box::new(|| {})),
        };
        let h = relay_headers(&open, "pc.example.com");
        let peer = PeerInfo::classify("127.0.0.1", &h);
        assert_eq!(peer.via, "relay");
        assert_eq!(peer.remote_ip, "203.0.113.9");
        assert!(!peer.trusted_local && peer.proxied);
        assert_eq!(peer.rate_key(false), "fwd:203.0.113.9");
        assert_eq!(h["origin"], "https://pc.example.com");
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
