//! The svc pipe: a named pipe (Windows) or a Unix socket (macOS) that only the engine uses.
//!
//! One JSON object per line. The handshake proves on both sides that the peer knows the secret
//! the host handed to the engine; then the engine forwards calls and the services push events.
//! The pipe (tp-ipc) is open to the current user and SYSTEM only.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use crate::auth::{client_proof, ct_eq, new_nonce, server_proof, valid_nonce};
use crate::error::{SvcError, SvcResult};
use crate::ptysess::Responder;
use crate::rpc;
use crate::svccore::{to_line, touch_recent, Caller, Core};
use crate::util::{is_id_byte, lock, str_of};

pub(crate) use tp_ipc::pipe::{bind, Listener};

/// The whole handshake must finish within this time.
const HANDSHAKE: Duration = Duration::from_secs(5);
/// A line before authentication is at most this long.
const PRE_AUTH_CAP: usize = 4096;
/// A line after authentication is at most this long.
const LINE_CAP: usize = 24 * 1024 * 1024;
/// At most this many calls run at once per link.
const MAX_INFLIGHT: usize = 64;
/// The features of the `ready` line (plus `pty2` while the terminal host is termpocket-ptyd).
const FEATURES: [&str; 8] = [
    "fs",
    "git",
    "workspace",
    "state",
    "buffer",
    "sync",
    "syncAuto",
    "gitClone",
];
/// A client id is at most this long: a phone ("c12") or a VS Code window's pseudo client
/// `vs:<windowId>` (a UUID; the engine caps window ids at 200 characters), never cut.
const CLIENT_ID_MAX: usize = 256;
/// After a failed accept, the next one waits this long.
const ACCEPT_RETRY: Duration = Duration::from_millis(250);
/// The engine's pre-M5 `pty.link` / `pty.unlink` / `pty.live` / `pty.attention` ops were
/// reported once.
static OLD_PTY_OPS: AtomicBool = AtomicBool::new(false);

/// Per client of a link: (calls in flight, the client closed meanwhile).
type ClientCalls = HashMap<String, (usize, bool)>;

/// Accepts clients until the runtime shuts down.
pub async fn accept_loop(core: Arc<Core>, mut listener: Listener, secret: Arc<String>) {
    loop {
        match listener.accept().await {
            Ok(stream) => {
                tokio::spawn(serve(Arc::clone(&core), stream, Arc::clone(&secret)));
            }
            Err(e) => {
                core.log(&e);
                if core.is_stopping() {
                    return;
                }
                tokio::time::sleep(ACCEPT_RETRY).await;
            }
        }
    }
}

/// One engine connection: handshake, `ready`, then calls and ops until EOF.
async fn serve<S>(core: Arc<Core>, stream: S, secret: Arc<String>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let shake = handshake(&mut reader, &mut write_half, &secret);
    let refused = match tokio::time::timeout(HANDSHAKE, shake).await {
        Ok(Ok(())) => None,
        Ok(Err(why)) => Some(why),
        Err(_) => Some("timed out".to_string()),
    };
    if let Some(why) = refused {
        core.log(&format!("a pipe client failed the handshake: {why}"));
        return;
    }
    let (tx, rx) = unbounded_channel::<String>();
    let shown = host_view(&core);
    if let Some(line) = ready_line(&core) {
        let _ = tx.send(line);
    }
    tokio::spawn(write_loop(write_half, rx));
    let link = core.add_link(tx.clone());
    // A terminal host that changed before the link was registered was announced without it.
    let changed = host_view(&core) != shown;
    if let Some(line) = features_line(&core).filter(|_| changed) {
        let _ = tx.send(line);
    }
    crate::syncnet::attach(&core, link, tx.clone());
    core.log(&format!("engine link {link} connected"));
    let ctx = LinkCtx {
        core: Arc::clone(&core),
        link,
        tx,
        inflight: Arc::new(AtomicUsize::new(0)),
        clients: Arc::default(),
    };
    read_loop(&ctx, &mut reader).await;
    if core.remove_link(link) {
        touch_recent(&core);
    }
    crate::ptysess::on_link_closed(&core, link);
    crate::syncauto::forget_holds(&core, link, None);
    core.log(&format!("engine link {link} closed"));
}

/// hello (client nonce) → hello (server nonce and proof) → auth (client proof).
async fn handshake<R, W>(reader: &mut R, writer: &mut W, secret: &str) -> Result<(), String>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = Vec::new();
    let hello = read_json_line(reader, &mut buf).await?;
    let cn = str_of(&hello, "nonce");
    if str_of(&hello, "op") != "hello" || !valid_nonce(cn) {
        return Err("expected hello with a valid nonce".to_string());
    }
    let sn = new_nonce()?;
    let proof = server_proof(secret, cn, &sn)?;
    let pid = std::process::id();
    let reply = json!({"t": "hello", "nonce": sn, "proof": proof, "protocol": 1, "pid": pid});
    let Some(line) = to_line(&reply) else {
        return Err("could not encode hello".to_string());
    };
    if let Err(e) = writer.write_all(line.as_bytes()).await {
        return Err(e.to_string());
    }
    let auth = read_json_line(reader, &mut buf).await?;
    let want = client_proof(secret, cn, &sn)?;
    let got = str_of(&auth, "proof");
    if str_of(&auth, "op") != "auth" || !ct_eq(got.as_bytes(), want.as_bytes()) {
        return Err("wrong proof".to_string());
    }
    Ok(())
}

/// One pre-authentication line as JSON.
async fn read_json_line<R>(reader: &mut R, buf: &mut Vec<u8>) -> Result<Value, String>
where
    R: AsyncBufRead + Unpin,
{
    match read_line_capped(reader, PRE_AUTH_CAP, buf).await {
        Ok(Some(())) => serde_json::from_slice(buf).map_err(|e| e.to_string()),
        Ok(None) => Err("closed".to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// Reads one line of at most `cap` bytes into `buf` (without the newline). `None` at EOF; an
/// error when the line is longer.
async fn read_line_capped<R>(
    r: &mut R,
    cap: usize,
    buf: &mut Vec<u8>,
) -> std::io::Result<Option<()>>
where
    R: AsyncBufRead + Unpin,
{
    buf.clear();
    let limit = cap as u64 + 1;
    let n = (&mut *r).take(limit).read_until(b'\n', buf).await?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
        return Ok(Some(()));
    }
    if buf.len() > cap {
        let e = std::io::Error::new(std::io::ErrorKind::InvalidData, "line too long");
        return Err(e);
    }
    Ok(Some(()))
}

/// Writes every line of the link in order (responses and events never interleave).
async fn write_loop<W>(mut writer: W, mut rx: UnboundedReceiver<String>)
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

fn ready_line(core: &Core) -> Option<String> {
    let frame = json!({
        "t": "ready",
        "protocol": 1,
        "version": core.version,
        "features": features(core),
        "pty": pty_info(core),
    });
    to_line(&frame)
}

/// The features of the `ready` and `features` lines.
fn features(core: &Core) -> Vec<&'static str> {
    let mut all = FEATURES.to_vec();
    if core.host.pty2() {
        all.push("pty2");
    }
    if core.host.titles() {
        all.push("ptyTitle");
    }
    all
}

/// The terminal host as the engine shows it: `{mode, pid, version, startedAt}`.
fn pty_info(core: &Core) -> Value {
    let status = core.host.status();
    let pid = (status.pid > 0).then_some(status.pid);
    let started = (status.started_at > 0).then_some(status.started_at);
    let version = (!status.version.is_empty()).then_some(status.version);
    json!({"mode": status.mode, "pid": pid, "version": version, "startedAt": started})
}

/// Tells every engine link that the features or the terminal host changed
/// (`{"t":"features","features","pty"}`); nothing when the line would repeat the last one.
pub(crate) fn announce(core: &Core) {
    let Some(line) = features_line(core) else {
        return;
    };
    if core.host.mark_announced(&line) {
        core.broadcast_line(&line);
    }
}

fn features_line(core: &Core) -> Option<String> {
    let frame = json!({"t": "features", "features": features(core), "pty": pty_info(core)});
    to_line(&frame)
}

/// The features and the terminal host as an engine is told them.
fn host_view(core: &Core) -> (Vec<&'static str>, Value) {
    (features(core), pty_info(core))
}

/// One authenticated link.
struct LinkCtx {
    core: Arc<Core>,
    link: u64,
    tx: UnboundedSender<String>,
    inflight: Arc<AtomicUsize>,
    clients: Arc<Mutex<ClientCalls>>,
}

async fn read_loop<R>(ctx: &LinkCtx, reader: &mut R)
where
    R: AsyncBufRead + Unpin,
{
    let mut buf = Vec::new();
    loop {
        match read_line_capped(reader, LINE_CAP, &mut buf).await {
            Ok(Some(())) => {}
            Ok(None) => return,
            Err(e) => {
                ctx.core
                    .log(&format!("engine link {} failed: {e}", ctx.link));
                return;
            }
        }
        if buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(msg) = serde_json::from_slice::<Value>(&buf) else {
            ctx.core
                .log(&format!("engine link {} sent invalid JSON", ctx.link));
            return;
        };
        on_message(ctx, &msg);
    }
}

fn on_message(ctx: &LinkCtx, msg: &Value) {
    match str_of(msg, "op") {
        "call" => on_call(ctx, msg),
        "client.closed" => on_client_closed(ctx, msg),
        "engine" => on_engine(&ctx.core, msg),
        "pty.mirror" => on_mirror(&ctx.core, msg),
        "pty.link" | "pty.unlink" | "pty.live" | "pty.attention" => on_old_pty_op(&ctx.core),
        "net.res" => crate::syncnet::on_response(&ctx.core, msg),
        "sync.net" => crate::syncnet::on_state(&ctx.core, msg),
        "sync.push" => crate::syncstore::on_push(&ctx.core, msg),
        _ => {}
    }
}

/// Runs a call on the blocking pool; more than [`MAX_INFLIGHT`] at once → E_BUSY.
fn on_call(ctx: &LinkCtx, msg: &Value) {
    let id = msg.get("id").cloned().unwrap_or_default();
    if on_inline_call(ctx, msg, &id) {
        return;
    }
    if ctx.inflight.load(Ordering::SeqCst) >= MAX_INFLIGHT {
        let busy = SvcError::new("E_BUSY", "too many requests");
        send(&ctx.tx, &response(&id, Err(busy)));
        return;
    }
    ctx.inflight.fetch_add(1, Ordering::SeqCst);
    let m = str_of(msg, "m").to_string();
    let p = msg.get("p").cloned().unwrap_or_default();
    let client = msg.get("client").cloned().unwrap_or_default();
    let caller = caller_from(&ctx.core, ctx.link, &client);
    let who = caller.client.clone();
    begin_call(&ctx.clients, &who);
    let core = Arc::clone(&ctx.core);
    let tx = ctx.tx.clone();
    let inflight = Arc::clone(&ctx.inflight);
    let clients = Arc::clone(&ctx.clients);
    let link = ctx.link;
    tokio::spawn(async move {
        let worker = Arc::clone(&core);
        let work = move || rpc::dispatch(&worker, &m, &p, &caller);
        let joined = tokio::task::spawn_blocking(work).await;
        inflight.fetch_sub(1, Ordering::SeqCst);
        end_call(&core, link, &clients, &who);
        let result = joined.unwrap_or_else(|_| Err(internal_error()));
        send(&tx, &response(&id, result));
    });
}

/// The `pty.*` calls that run in order on this task (§7.1): no E_BUSY, no room, no wait for the
/// terminal host. True when `msg` was one of them.
fn on_inline_call(ctx: &LinkCtx, msg: &Value, id: &Value) -> bool {
    let m = str_of(msg, "m");
    if !m.starts_with("pty.") {
        return false;
    }
    let empty = Value::Object(Map::new());
    let p = msg.get("p").filter(|p| p.is_object()).unwrap_or(&empty);
    let client = msg.get("client").cloned().unwrap_or_default();
    let caller = caller_from(&ctx.core, ctx.link, &client);
    let out = Responder::link(id.clone(), ctx.tx.clone());
    crate::ptyrpc::inline(&ctx.core, m, p, &caller, out)
}

/// Counts a call of client `who` as in flight.
fn begin_call(clients: &Mutex<ClientCalls>, who: &str) {
    if who.is_empty() {
        return;
    }
    let mut map = lock(clients);
    map.entry(who.to_string()).or_insert((0, false)).0 += 1;
}

/// A call ended. The call joined a room after it succeeded, so a client that closed meanwhile,
/// or a link that went away meanwhile, leaves again (no member stays behind for good).
fn end_call(core: &Arc<Core>, link: u64, clients: &Mutex<ClientCalls>, who: &str) {
    let mut removed = false;
    if !who.is_empty() && finish_call(clients, who) {
        removed |= lock(&core.rooms).leave_client(link, who);
    }
    if !core.has_link(link) {
        removed |= lock(&core.rooms).drop_link(link);
    }
    if removed {
        touch_recent(core);
    }
}

/// True when this was the last call of `who` in flight and the client has closed.
fn finish_call(clients: &Mutex<ClientCalls>, who: &str) -> bool {
    let mut map = lock(clients);
    let Some(entry) = map.get_mut(who) else {
        return false;
    };
    entry.0 = entry.0.saturating_sub(1);
    if entry.0 > 0 {
        return false;
    }
    let closed = entry.1;
    map.remove(who);
    closed
}

fn internal_error() -> SvcError {
    SvcError::new("E_IO", "internal error")
}

/// The `res` line of request `id`.
pub(crate) fn response_line(id: &Value, result: SvcResult) -> Option<String> {
    to_line(&response(id, result))
}

fn response(id: &Value, result: SvcResult) -> Value {
    match result {
        Ok(r) => json!({"t": "res", "id": id, "ok": true, "r": r}),
        Err(e) => error_frame(id, e),
    }
}

/// `{"t":"res","id","ok":false,"e","code"[,"data"]}`.
fn error_frame(id: &Value, e: SvcError) -> Value {
    let mut frame = json!({"t": "res", "id": id, "ok": false, "e": e.message, "code": e.code});
    if let (Some(data), Value::Object(map)) = (e.data, &mut frame) {
        map.insert("data".to_string(), data);
    }
    frame
}

fn send(tx: &UnboundedSender<String>, frame: &Value) {
    if let Some(line) = to_line(frame) {
        let _ = tx.send(line);
    }
}

/// The engine's client closed: it leaves every room of this link (again when its calls still
/// in flight end, see [`end_call`]).
fn on_client_closed(ctx: &LinkCtx, msg: &Value) {
    let client = msg.get("client").cloned().unwrap_or_default();
    let id = client_id(&client);
    if id.is_empty() {
        return;
    }
    if let Some(entry) = lock(&ctx.clients).get_mut(&id) {
        entry.1 = true;
    }
    let removed = lock(&ctx.core.rooms).leave_client(ctx.link, &id);
    if removed {
        touch_recent(&ctx.core);
    }
    crate::ptysess::on_client_closed(&ctx.core, ctx.link, &id);
    crate::syncauto::forget_holds(&ctx.core, ctx.link, Some(id.as_str()));
}

/// The engine's client id ("c12", "vs:<windowId>"), cut to [`CLIENT_ID_MAX`] characters.
fn client_id(client: &Value) -> String {
    str_of(client, "id").chars().take(CLIENT_ID_MAX).collect()
}

fn on_engine(core: &Core, msg: &Value) {
    core.set_engine(str_of(msg, "hostname"), str_of(msg, "machineId"));
}

/// `pty.mirror {id, windowId|null}`: the VS Code window that mirrors a terminal.
fn on_mirror(core: &Arc<Core>, msg: &Value) {
    let window = msg.get("windowId").and_then(Value::as_str);
    let window = window.filter(|w| !w.is_empty());
    crate::ptysess::mirror(core, str_of(msg, "id"), window);
}

/// The services keep the terminals' workspaces and attention themselves now: the old engine ops
/// are ignored (reported once).
fn on_old_pty_op(core: &Core) {
    if !OLD_PTY_OPS.swap(true, Ordering::Relaxed) {
        core.log("debug: ignoring the engine's old pty link ops");
    }
}

/// The caller of a forwarded call, from the engine's `client`.
fn caller_from(core: &Core, link: u64, client: &Value) -> Caller {
    let id = client_id(client);
    let via = match str_of(client, "via") {
        "relay" => "relay",
        "tailscale" => "tailscale",
        _ => "direct",
    };
    let local = client.get("local").and_then(Value::as_bool) == Some(true);
    let device = device_name(core, client, via, local);
    Caller {
        link,
        client: id,
        via: via.to_string(),
        device,
        device_id: device_id_of(client),
        local,
    }
}

/// The engine's `deviceId` ("local", "legacy", "d_…"): `^[A-Za-z0-9_-]{1,64}$`, else "".
fn device_id_of(client: &Value) -> String {
    let id = str_of(client, "deviceId");
    let valid = (1..=64).contains(&id.len()) && id.bytes().all(is_id_byte);
    if !valid {
        return String::new();
    }
    id.to_string()
}

/// The name other devices see: the client's own, the PC's for a local one, else a generic one.
fn device_name(core: &Core, client: &Value, via: &str, local: bool) -> String {
    let own = str_of(client, "device").trim();
    if !own.is_empty() {
        return own.chars().take(64).collect();
    }
    if local {
        let host = core.engine_host();
        if host.is_empty() {
            return "this PC".to_string();
        }
        return host;
    }
    match via {
        "relay" => "a device via the relay".to_string(),
        "tailscale" => "a device over Tailscale".to_string(),
        _ => "another device".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ptyhost::Status;
    use crate::svccore::{test_core, test_pipe_name};
    use tokio::io::{ReadHalf, WriteHalf};

    #[cfg(windows)]
    type Stream = tokio::net::windows::named_pipe::NamedPipeClient;
    #[cfg(unix)]
    type Stream = tokio::net::UnixStream;

    type Reader = BufReader<ReadHalf<Stream>>;

    const SECRET: &str = "test-secret-not-the-real-one";

    fn runtime() -> tokio::runtime::Runtime {
        let mut builder = tokio::runtime::Builder::new_current_thread();
        builder.enable_all().build().unwrap()
    }

    #[cfg(windows)]
    async fn connect(name: &str) -> Stream {
        use tokio::net::windows::named_pipe::ClientOptions;
        for _ in 0..100 {
            if let Ok(client) = ClientOptions::new().open(name) {
                return client;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        ClientOptions::new().open(name).unwrap()
    }

    #[cfg(unix)]
    async fn connect(name: &str) -> Stream {
        tokio::net::UnixStream::connect(name).await.unwrap()
    }

    async fn start(core: &Arc<Core>, name: &str) -> (Reader, WriteHalf<Stream>) {
        let listener = bind(name).unwrap();
        let secret = Arc::new(SECRET.to_string());
        tokio::spawn(accept_loop(Arc::clone(core), listener, secret));
        let (r, w) = tokio::io::split(connect(name).await);
        (BufReader::new(r), w)
    }

    async fn put(w: &mut WriteHalf<Stream>, v: &Value) {
        let line = to_line(v).unwrap();
        w.write_all(line.as_bytes()).await.unwrap();
    }

    async fn next(r: &mut Reader) -> Option<Value> {
        let mut buf = Vec::new();
        let read = read_line_capped(r, LINE_CAP, &mut buf);
        let got = tokio::time::timeout(Duration::from_secs(10), read).await;
        match got.unwrap() {
            Ok(Some(())) => Some(serde_json::from_slice(&buf).unwrap()),
            Ok(None) | Err(_) => None,
        }
    }

    /// Sends hello and returns (cn, sn) after checking the server's proof.
    async fn hello(r: &mut Reader, w: &mut WriteHalf<Stream>) -> (String, String) {
        let cn = new_nonce().unwrap();
        put(w, &json!({"op": "hello", "nonce": cn})).await;
        let reply = next(r).await.unwrap();
        assert_eq!(reply["t"], "hello");
        assert_eq!(reply["protocol"], 1);
        let sn = reply["nonce"].as_str().unwrap().to_string();
        let want = server_proof(SECRET, &cn, &sn).unwrap();
        assert_eq!(reply["proof"], want.as_str());
        (cn, sn)
    }

    fn cleanup(name: &str, base: &std::path::Path) {
        if cfg!(unix) {
            let _ = std::fs::remove_file(name);
        }
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn handshake_ready_and_calls() {
        let (core, base) = test_core("pipe-ok");
        let name = test_pipe_name("ok");
        runtime().block_on(async {
            let (mut r, mut w) = start(&core, &name).await;
            let (cn, sn) = hello(&mut r, &mut w).await;
            let proof = client_proof(SECRET, &cn, &sn).unwrap();
            put(&mut w, &json!({"op": "auth", "proof": proof})).await;
            let ready = next(&mut r).await.unwrap();
            assert_eq!(ready["t"], "ready");
            assert_eq!(ready["protocol"], 1);
            assert_eq!(ready["features"], json!(FEATURES));
            assert_eq!(ready["features"][5], "sync");
            assert_eq!(ready["features"][6], "syncAuto");
            assert_eq!(ready["features"][7], "gitClone");
            assert!(ready.get("ptyWs").is_none());
            assert_eq!(ready["pty"]["mode"], "none");
            assert!(ready["pty"]["pid"].is_null());
            let client = json!({"id": "c1", "via": "direct", "local": true});
            let call = json!({"op": "call", "id": 1, "m": "fs.roots", "p": {}, "client": client});
            put(&mut w, &call).await;
            let res = next(&mut r).await.unwrap();
            assert_eq!(res["t"], "res");
            assert_eq!(res["id"], 1);
            assert_eq!(res["ok"], true);
            assert!(res["r"].is_array());
            let call = json!({"op": "call", "id": "x", "m": "no.such", "p": {}, "client": client});
            put(&mut w, &call).await;
            let res = next(&mut r).await.unwrap();
            assert_eq!(res["id"], "x");
            assert_eq!(res["ok"], false);
            assert_eq!(res["code"], "E_NOMETHOD");
            let ws = "0123456789abcdef";
            let link = json!({"op": "pty.link", "id": "p1", "ws": ws, "createdAt": 5});
            put(&mut w, &link).await;
            let engine = json!({"op": "engine", "hostname": "PC-1", "machineId": "x"});
            put(&mut w, &engine).await;
            let call = json!({"op": "call", "id": 2, "m": "no.such", "client": client});
            put(&mut w, &call).await;
            next(&mut r).await.unwrap();
            // The old link ops are ignored: the services link terminals themselves.
            assert_eq!(lock(&core.ptylinks).live_count(ws), 0);
            assert_eq!(core.engine_host(), "PC-1");
            // An inline terminal call answers in order, even with no terminal host.
            let p = json!({"id": "p9", "d": "x"});
            let call = json!({"op": "call", "id": 3, "m": "pty.input", "p": p, "client": client});
            put(&mut w, &call).await;
            let res = next(&mut r).await.unwrap();
            assert_eq!(res["id"], 3);
            assert_eq!(res["e"], "no such session: p9");
            let call = json!({"op": "call", "id": 4, "m": "pty.list", "client": client});
            put(&mut w, &call).await;
            let res = next(&mut r).await.unwrap();
            assert_eq!(res["r"], json!([]));
        });
        cleanup(&name, &base);
    }

    #[test]
    fn a_wrong_client_proof_is_closed() {
        let (core, base) = test_core("pipe-proof");
        let name = test_pipe_name("proof");
        runtime().block_on(async {
            let (mut r, mut w) = start(&core, &name).await;
            let (cn, sn) = hello(&mut r, &mut w).await;
            let proof = server_proof(SECRET, &cn, &sn).unwrap();
            put(&mut w, &json!({"op": "auth", "proof": proof})).await;
            assert!(next(&mut r).await.is_none());
        });
        cleanup(&name, &base);
    }

    #[test]
    fn a_long_line_before_auth_is_closed() {
        let (core, base) = test_core("pipe-long");
        let name = test_pipe_name("long");
        runtime().block_on(async {
            let (mut r, mut w) = start(&core, &name).await;
            let mut line = "a".repeat(5000);
            line.push('\n');
            let _ = w.write_all(line.as_bytes()).await;
            assert!(next(&mut r).await.is_none());
        });
        cleanup(&name, &base);
    }

    #[test]
    fn callers_get_a_device_name() {
        let (core, base) = test_core("pipe-device");
        let phone = "d_0123456789ABCDEFGHJKMNPQRS";
        let client = json!({"id": "c9", "device": " Phone ", "via": "relay", "deviceId": phone});
        let named = caller_from(&core, 3, &client);
        assert_eq!(named.device, "Phone");
        assert_eq!(named.via, "relay");
        assert_eq!(named.client, "c9");
        assert_eq!(named.device_id, phone);
        let client = json!({"id": "c1", "local": true, "deviceId": "local"});
        let local = caller_from(&core, 3, &client);
        assert_eq!(local.device, "this PC");
        assert_eq!(local.device_id, "local");
        core.set_engine("PC-1", "");
        let local = caller_from(&core, 3, &json!({"id": "c1", "local": true}));
        assert_eq!(local.device, "PC-1");
        assert!(local.device_id.is_empty());
        let relay = caller_from(&core, 3, &json!({"id": "c2", "via": "relay"}));
        assert_eq!(relay.device, "a device via the relay");
        let client = json!({"id": "c4", "via": "tailscale", "deviceId": "legacy"});
        let tailnet = caller_from(&core, 3, &client);
        assert_eq!(tailnet.via, "tailscale");
        assert_eq!(tailnet.device, "a device over Tailscale");
        assert_eq!(tailnet.device_id, "legacy");
        let other = caller_from(&core, 3, &json!({"id": "c3", "via": "host"}));
        assert_eq!(other.device, "another device");
        assert_eq!(other.via, "direct");
        for bad in [json!("x y"), json!(""), json!(7), json!("d".repeat(65))] {
            let client = json!({"id": "c5", "deviceId": bad});
            let caller = caller_from(&core, 3, &client);
            assert!(caller.device_id.is_empty(), "{bad}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The `workspace.changed {reason:"recent"}` pushes received so far; with `want_one`, waits
    /// up to 5 s for the first one.
    fn presence_pushes(rx: &mut UnboundedReceiver<String>, want_one: bool) -> usize {
        let mut n = 0;
        for _ in 0..100 {
            while let Ok(line) = rx.try_recv() {
                let frame: Value = serde_json::from_str(&line).unwrap();
                if frame["ev"] == "workspace.changed" && frame["p"]["reason"] == "recent" {
                    n += 1;
                }
            }
            if n > 0 || !want_one {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        n
    }

    #[test]
    fn old_pty_ops_are_ignored_and_leaving_a_room_reaches_recent() {
        let (core, base) = test_core("pipe-attention");
        let ws = "0123456789abcdef";
        let (tx, mut rx) = unbounded_channel::<String>();
        let link = core.add_link(tx.clone());
        let ctx = LinkCtx {
            core: Arc::clone(&core),
            link,
            tx,
            inflight: Arc::new(AtomicUsize::new(0)),
            clients: Arc::default(),
        };
        let linked = json!({"op": "pty.link", "id": "p1", "ws": ws, "createdAt": 5});
        on_message(&ctx, &linked);
        let ids = json!({"op": "pty.attention", "ids": ["p1", "p7"]});
        on_message(&ctx, &ids);
        assert_eq!(lock(&core.ptylinks).live_count(ws), 0);
        assert_eq!(lock(&core.ptylinks).attention_count(ws), 0);
        // A client that leaves its room is a presence change.
        lock(&core.rooms).join(ws, &Caller::test(link, "c1"));
        let closed = json!({"op": "client.closed", "client": {"id": "c1"}});
        on_message(&ctx, &closed);
        assert_eq!(core.room_size(ws), 0);
        assert_eq!(presence_pushes(&mut rx, true), 1);
        on_message(&ctx, &closed);
        std::thread::sleep(Duration::from_millis(1300));
        assert_eq!(presence_pushes(&mut rx, false), 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    fn status(mode: &'static str, version: &str, pid: u64) -> Status {
        Status {
            mode,
            version: version.to_string(),
            pid,
            started_at: 7,
        }
    }

    fn features_of(rx: &mut UnboundedReceiver<String>) -> Value {
        let line: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(line["t"], "features");
        line
    }

    #[test]
    fn the_features_line_follows_the_terminal_host() {
        let (core, base) = test_core("pipe-features");
        let (tx, mut rx) = unbounded_channel::<String>();
        core.add_link(tx);
        let (host, _lines) = unbounded_channel::<String>();
        core.host.connect(host.clone(), status("ptyd", "2.0.0", 42));
        announce(&core);
        let line = features_of(&mut rx);
        assert_eq!(line["features"][8], "pty2");
        let pty = json!({"mode": "ptyd", "pid": 42, "version": "2.0.0", "startedAt": 7});
        assert_eq!(line["pty"], pty);
        // Nothing changed: nothing is sent.
        announce(&core);
        assert!(rx.try_recv().is_err());
        let ready: Value = serde_json::from_str(&ready_line(&core).unwrap()).unwrap();
        assert_eq!(ready["features"][8], "pty2");
        assert_eq!(ready["pty"], pty);
        // The Node host (basic mode): no pty2.
        core.host.connect(host, status("node", "1.0.0", 43));
        announce(&core);
        let line = features_of(&mut rx);
        assert_eq!(line["features"], json!(FEATURES));
        assert_eq!(line["pty"]["mode"], "node");
        assert_eq!(line["pty"]["pid"], 43);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn no_member_stays_behind_after_a_late_call() {
        let (core, base) = test_core("pipe-late");
        let ws = "0123456789abcdef";
        let (tx, _rx) = unbounded_channel::<String>();
        let link = core.add_link(tx.clone());
        let ctx = LinkCtx {
            core: Arc::clone(&core),
            link,
            tx,
            inflight: Arc::new(AtomicUsize::new(0)),
            clients: Arc::default(),
        };
        // The client closes while its call runs; the call joins the room when it succeeds.
        begin_call(&ctx.clients, "c1");
        let closed = json!({"op": "client.closed", "client": {"id": "c1"}});
        on_message(&ctx, &closed);
        lock(&core.rooms).join(ws, &Caller::test(link, "c1"));
        end_call(&core, link, &ctx.clients, "c1");
        assert_eq!(core.room_size(ws), 0);
        assert!(lock(&ctx.clients).is_empty());
        // A client that stays keeps its room.
        begin_call(&ctx.clients, "c2");
        lock(&core.rooms).join(ws, &Caller::test(link, "c2"));
        end_call(&core, link, &ctx.clients, "c2");
        assert_eq!(core.room_size(ws), 1);
        // The link goes away while a call runs.
        begin_call(&ctx.clients, "c3");
        core.remove_link(link);
        lock(&core.rooms).join(ws, &Caller::test(link, "c3"));
        end_call(&core, link, &ctx.clients, "c3");
        assert_eq!(core.room_size(ws), 0);
        let _ = std::fs::remove_dir_all(&base);
    }
}
