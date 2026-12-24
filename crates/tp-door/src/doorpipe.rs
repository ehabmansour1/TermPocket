//! The door pipe (m67 §4.7, M6 only): the Node engine connects here instead of to tp-services'
//! pipe. Same handshake as tp-services (`hello`/`auth`, 5 s, 4 KiB before auth, 24 MiB after);
//! then one in-process services link per connection. Lines from Node are forwarded to that link,
//! except the door's own ops and calls; lines from the link go back to Node in order, interleaved
//! with the door's lines (`relay`, `door`, `log`, `evt`, `bin`, door `res`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tp_ipc::frame::{read_line, ReadErr};
use tp_ipc::pipe::Listener;

use crate::door::{caller_from, is_helper_method, Core, DoorError};
use crate::lines;
use crate::util::{ct_eq, hmac_b64url};

const HANDSHAKE: Duration = Duration::from_secs(5);
const PRE_AUTH_CAP: usize = 4096;
const LINE_CAP: usize = 24 * 1024 * 1024;
const ACCEPT_RETRY: Duration = Duration::from_millis(250);
/// Door calls in flight per Node link (review RC4); they do not count against tp-services' cap.
const MAX_DOOR_CALLS: usize = 256;
const SERVER_LABEL: &str = "termpocket-svc";
const CLIENT_LABEL: &str = "termpocket-svcclient";

/// Accepts Node engines until the door stops. Supervised (door.rs): the listener is shared so a
/// restarted loop keeps the bound name.
pub(crate) async fn accept_loop(core: Arc<Core>, listener: Arc<tokio::sync::Mutex<Listener>>) {
    let mut listener = listener.lock().await;
    loop {
        if core.is_stopping() {
            return;
        }
        match listener.accept().await {
            Ok(stream) => {
                tokio::spawn(serve(Arc::clone(&core), stream));
            }
            Err(e) => {
                core.log.scope("door").warn(&e);
                tokio::time::sleep(ACCEPT_RETRY).await;
            }
        }
    }
}

fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or_default()
}

/// One Node connection.
async fn serve<S>(core: Arc<Core>, stream: S)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let log = core.log.scope("door");
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let shake = handshake(&mut reader, &mut write_half, &core.secret);
    let refused = match tokio::time::timeout(HANDSHAKE, shake).await {
        Ok(Ok(())) => None,
        Ok(Err(why)) => Some(why),
        Err(_) => Some("timed out".to_string()),
    };
    if let Some(why) = refused {
        log.warn(&format!("a pipe client failed the handshake: {why}"));
        return;
    }
    let opts = tp_services::LinkOptions::default();
    let attached = core.services.attach_local(opts);
    let (link, mut ready) = match attached {
        Ok(attached) => attached,
        Err(e) => {
            log.warn(&format!("the engine could not attach: {e}"));
            return;
        }
    };
    if let Value::Object(map) = &mut ready {
        map.insert("door".to_string(), Value::from(core.offer.clone()));
    }
    let (out, out_rx) = mpsc::unbounded_channel::<String>();
    let _ = out.send(lines::to_line(&ready));
    tokio::spawn(write_loop(write_half, out_rx));
    let id = core.add_link(out.clone());
    log.info(&format!("engine connected to the door (link {id})"));
    let sender = link.sender();
    let forward = out.clone();
    let forwarder = tokio::spawn(async move {
        let mut link = link;
        while let Some(line) = link.recv().await {
            if forward.send(line).is_err() {
                break;
            }
        }
    });
    let inflight = Arc::new(AtomicUsize::new(0));
    let conn = Conn {
        core: &core,
        id,
        sender: &sender,
        out: &out,
        inflight: &inflight,
    };
    loop {
        let line = match read_line(&mut reader, LINE_CAP).await {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(ReadErr::TooLong) => {
                log.warn(&format!("engine link {id} sent a line that is too long"));
                break;
            }
            Err(ReadErr::Io(_)) => break,
        };
        conn.on_line(&line);
    }
    core.remove_link(id);
    forwarder.abort();
    log.info(&format!("engine left the door (link {id})"));
}

/// hello (client nonce) → hello (server nonce and proof) → auth (client proof).
async fn handshake<R, W>(
    reader: &mut BufReader<R>,
    writer: &mut W,
    secret: &str,
) -> Result<(), String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let hello = read_json(reader).await?;
    let cn = str_of(&hello, "nonce");
    if str_of(&hello, "op") != "hello" || !tp_ipc::auth::valid_nonce(cn) {
        return Err("expected hello with a valid nonce".to_string());
    }
    let sn = tp_ipc::auth::new_nonce()?;
    let proof = hmac_b64url(secret, SERVER_LABEL, cn, &sn);
    let pid = std::process::id();
    let reply = json!({"t": "hello", "nonce": sn, "proof": proof, "protocol": 1, "pid": pid});
    let line = lines::to_line(&reply);
    let sent = writer.write_all(line.as_bytes()).await;
    sent.map_err(|e| e.to_string())?;
    writer.flush().await.map_err(|e| e.to_string())?;
    let auth = read_json(reader).await?;
    let want = hmac_b64url(secret, CLIENT_LABEL, &sn, cn);
    let got = str_of(&auth, "proof");
    if str_of(&auth, "op") != "auth" || !ct_eq(got.as_bytes(), want.as_bytes()) {
        return Err("wrong proof".to_string());
    }
    Ok(())
}

async fn read_json<R: AsyncRead + Unpin>(reader: &mut BufReader<R>) -> Result<Value, String> {
    match read_line(reader, PRE_AUTH_CAP).await {
        Ok(Some(line)) => serde_json::from_str(&line).map_err(|e| e.to_string()),
        Ok(None) => Err("closed".to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// Writes every line in order (one writer per Node link).
async fn write_loop<W>(mut writer: W, mut rx: mpsc::UnboundedReceiver<String>)
where
    W: AsyncWrite + Unpin,
{
    while let Some(line) = rx.recv().await {
        if writer.write_all(line.as_bytes()).await.is_err() {
            return;
        }
        if writer.flush().await.is_err() {
            return;
        }
    }
    let _ = writer.shutdown().await;
}

/// One Node link's read side.
struct Conn<'a> {
    core: &'a Arc<Core>,
    id: u64,
    sender: &'a tp_services::LinkSender,
    out: &'a mpsc::UnboundedSender<String>,
    inflight: &'a Arc<AtomicUsize>,
}

impl Conn<'_> {
    fn on_line(&self, line: &str) {
        let text = line.trim();
        if text.is_empty() {
            return;
        }
        let scrubbed = tp_ipc::frame::scrub_lone_surrogates(text);
        let Ok(msg) = serde_json::from_str::<Value>(&scrubbed) else {
            // tp-services logs and ignores it.
            self.sender.send(text);
            return;
        };
        let op = str_of(&msg, "op");
        match op {
            "engine" => {
                self.core.on_engine(self.id, &msg);
                self.sender.send(text);
            }
            "relay.tags" => self.core.on_relay_tags(self.id, &msg),
            "call" => {
                let m = str_of(&msg, "m");
                let relay_part = m.starts_with("relay.") || m.starts_with("syncnet.");
                let delegated = relay_part && self.core.link_delegates_relay(self.id);
                let helper_part = self.core.offers("helper") && is_helper_method(m);
                if m.starts_with("door.") || delegated || helper_part {
                    self.door_call(&msg, m);
                } else {
                    self.sender.send(text);
                }
            }
            "client.closed" => {
                let id = msg.pointer("/client/id").and_then(Value::as_str);
                if let Some(id) = id.filter(|id| !id.is_empty()) {
                    self.core.on_client_closed(self.id, id);
                }
                self.sender.send(text);
            }
            "client.buffered" => self.core.on_client_buffered(self.id, &msg),
            "sync.net" | "sync.push" | "net.res" => {
                if self.core.link_delegates_relay(self.id) {
                    let note = format!("door: dropped {op} from the engine (sync is delegated)");
                    self.core.log.debug(&note);
                } else if op == "net.res" {
                    // The answer to a `t:"net"` the door forwarded from its own link.
                    self.core.to_door_link(text);
                } else {
                    self.sender.send(text);
                }
            }
            _ => self.sender.send(text),
        }
    }

    fn door_call(&self, msg: &Value, m: &str) {
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        if self.inflight.load(Ordering::SeqCst) >= MAX_DOOR_CALLS {
            let busy = DoorError {
                code: Some("E_BUSY"),
                message: "too many requests".to_string(),
                data: None,
            };
            let _ = self
                .out
                .send(lines::to_line(&lines::res_frame(&id, Err(busy))));
            return;
        }
        self.inflight.fetch_add(1, Ordering::SeqCst);
        let p = match msg.get("p") {
            Some(p) if p.is_object() => p.clone(),
            _ => json!({}),
        };
        let caller = caller_from(msg.get("client").unwrap_or(&Value::Null));
        // Started here, in line order: one client's input keeps its order.
        let call = self.core.dispatch(self.id, m, p, caller);
        let out = self.out.clone();
        let inflight = Arc::clone(self.inflight);
        tokio::spawn(async move {
            let reply = call.await;
            inflight.fetch_sub(1, Ordering::SeqCst);
            let _ = out.send(lines::to_line(&lines::res_frame(&id, reply)));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::door::{start, DoorConfig, DoorMode};
    use std::path::PathBuf;
    use std::sync::Mutex;
    use tokio::io::AsyncBufReadExt;

    fn temp(name: &str) -> PathBuf {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("tp-door-pipe-{name}-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("config")).unwrap();
        std::fs::create_dir_all(dir.join("data")).unwrap();
        dir
    }

    fn pipe_name(name: &str) -> String {
        let pid = std::process::id();
        if cfg!(windows) {
            format!(r"\\.\pipe\tp-door-test-{name}-{pid}")
        } else {
            let file = format!("tp-door-test-{name}-{pid}.sock");
            let path = std::env::temp_dir().join(file);
            path.to_string_lossy().into_owned()
        }
    }

    type Lines = tokio::io::Lines<BufReader<tokio::io::ReadHalf<tp_ipc::pipe::Stream>>>;
    type Writer = tokio::io::WriteHalf<tp_ipc::pipe::Stream>;

    async fn send(wr: &mut Writer, v: &Value) {
        let line = lines::to_line(v);
        wr.write_all(line.as_bytes()).await.unwrap();
    }

    async fn next_json(lines: &mut Lines) -> Value {
        let read = tokio::time::timeout(Duration::from_secs(10), lines.next_line()).await;
        let line = read.unwrap().unwrap().unwrap();
        serde_json::from_str(&line).unwrap()
    }

    /// The next line with this `t` (others skipped).
    async fn next_t(lines: &mut Lines, t: &str) -> Value {
        loop {
            let v = next_json(lines).await;
            if v["t"] == t {
                return v;
            }
        }
    }

    #[test]
    fn node_delegates_the_relay_through_the_door_pipe() {
        let dir = temp("flow");
        let config_dir = dir.join("config");
        let svc_cfg = tp_services::Config {
            config_dir: config_dir.clone(),
            data_dir: dir.join("data"),
            pipe: None,
            bind_pipe: false,
            version: "0.0.0-test".to_string(),
            log: Some(Arc::new(|_: &str| {})),
        };
        let services = tp_services::start(svc_cfg).unwrap();
        let managed = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&managed);
        let name = pipe_name("flow");
        let door = start(DoorConfig {
            config_dir: config_dir.clone(),
            data_dir: dir.join("data"),
            version: "0.0.0-test".to_string(),
            services: services.clone(),
            mode: DoorMode::Proxy {
                pipe: Some(name.clone()),
            },
            web_root: None,
            helper_dir: None,
            demo_dir: None,
            on_line: Arc::new(move |l: &str| seen.lock().unwrap().push(l.to_string())),
            log: Arc::new(|_: &str| {}),
            host_pid: std::process::id(),
            #[cfg(feature = "test-knobs")]
            knobs: crate::door::Knobs::default(),
        })
        .unwrap();
        let handoff: Value = serde_json::from_str(door.handoff_line().unwrap().trim()).unwrap();
        assert_eq!(handoff["t"], "svc");
        assert_eq!(handoff["pipe"], name.as_str());
        let secret = handoff["secret"].as_str().unwrap().to_string();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let stream = tp_ipc::pipe::connect(&name, 5000).await.unwrap();
            let (rd, mut wr) = tokio::io::split(stream);
            let mut lines = BufReader::new(rd).lines();
            let cn = tp_ipc::auth::new_nonce().unwrap();
            let hello = json!({"op": "hello", "nonce": cn});
            send(&mut wr, &hello).await;
            let reply = next_json(&mut lines).await;
            let sn = reply["nonce"].as_str().unwrap().to_string();
            assert_eq!(reply["proof"], hmac_b64url(&secret, SERVER_LABEL, &cn, &sn));
            let proof = hmac_b64url(&secret, CLIENT_LABEL, &sn, &cn);
            let auth = json!({"op": "auth", "proof": proof});
            send(&mut wr, &auth).await;
            let ready = next_json(&mut lines).await;
            assert_eq!(ready["t"], "ready");
            assert_eq!(ready["door"], json!(["relay", "helper"]));
            let door_line = next_json(&mut lines).await;
            assert_eq!(door_line["t"], "door");
            assert_eq!(door_line["relay"], Value::Null);
            // No helper folder (or not Windows): the helper is not available (D14).
            let helper = json!({"running": false, "pid": null, "restarts": 0,
                "lastError": "windows helper not available"});
            assert_eq!(door_line["helper"], helper);
            assert_eq!(door_line["screen"], json!({"streams": 0}));
            assert_eq!(door_line["streaming"], json!([]));
            // The helper part's methods are answered by the door.
            let phone = json!({"id": "c1", "kind": "phone"});
            let p = json!({"pid": 2});
            let call = json!({"op": "call", "id": 7, "m": "proc.kill", "p": p, "client": phone});
            send(&mut wr, &call).await;
            let res = next_t(&mut lines, "res").await;
            let e = "refusing to kill system process 2";
            assert_eq!(res, json!({"t": "res", "id": 7, "ok": false, "e": e}));
            let p = json!({"seq": 1});
            let call = json!({"op": "call", "id": 8, "m": "screen.ack", "p": p, "client": phone});
            send(&mut wr, &call).await;
            let res = next_t(&mut lines, "res").await;
            assert_eq!(res, json!({"t": "res", "id": 8, "ok": true, "r": true}));
            let call = json!({"op": "call", "id": 9, "m": "clip.get", "p": {}, "client": phone});
            send(&mut wr, &call).await;
            let res = next_t(&mut lines, "res").await;
            assert_eq!((&res["id"], &res["ok"]), (&json!(9), &json!(false)));
            let buffered = json!({"op": "client.buffered", "client": {"id": "c1"}, "high": true});
            send(&mut wr, &buffered).await;
            let closed = json!({"op": "client.closed", "client": {"id": "c1"}});
            send(&mut wr, &closed).await;
            // A door.* method the door does not know.
            let local = json!({"local": true});
            let call = json!({"op": "call", "id": 1, "m": "door.nope", "p": {}, "client": local});
            send(&mut wr, &call).await;
            let res = next_t(&mut lines, "res").await;
            let want = json!({"t": "res", "id": 1, "ok": false, "e": "unknown method: door.nope"});
            assert_eq!(res, want);
            // The engine delegates the relay: no relay.json → off, to Node and to the host.
            let engine = json!({"op": "engine", "machineId": "01ABCDEFGH", "hostname": "pc",
                "version": "x", "port": 9, "delegate": ["relay"]});
            send(&mut wr, &engine).await;
            let relay = next_t(&mut lines, "relay").await;
            assert_eq!(relay, json!({"t": "relay", "state": "off"}));
            let m = "relay.share";
            let call = json!({"op": "call", "id": 2.0, "m": m, "p": {}, "client": local});
            send(&mut wr, &call).await;
            let res = next_t(&mut lines, "res").await;
            let want = json!({"t": "res", "id": 2, "ok": false, "e": "this PC does not use a relay",
                "code": "E_RELAY"});
            assert_eq!(res, want);
            // A bad proof is refused.
            let stream = tp_ipc::pipe::connect(&name, 5000).await.unwrap();
            let (rd, mut wr2) = tokio::io::split(stream);
            let mut other = BufReader::new(rd).lines();
            let cn = tp_ipc::auth::new_nonce().unwrap();
            send(&mut wr2, &json!({"op": "hello", "nonce": cn})).await;
            let _ = next_json(&mut other).await;
            send(&mut wr2, &json!({"op": "auth", "proof": "nope"})).await;
            let end = tokio::time::timeout(Duration::from_secs(10), other.next_line()).await;
            assert!(
                matches!(end, Ok(Ok(None)) | Ok(Err(_))),
                "closed after a wrong proof"
            );
        });
        let host_lines = managed.lock().unwrap().clone();
        let off = r#"{"state":"off","t":"relay"}"#;
        assert!(host_lines.iter().any(|l| l == off), "{host_lines:?}");
        assert_eq!(door.relay_snapshot(), Value::Null);
        door.stop();
        door.stop();
        assert!(door.handoff_line().is_err());
        services.shutdown();
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
