//! The svc pipe: a named pipe (Windows) or a Unix socket (macOS) that only the engine uses.
//!
//! One JSON object per line. The handshake proves on both sides that the peer knows the secret
//! the host handed to the engine; then the engine forwards calls and the services push events
//! (the dispatch is link.rs, shared with the in-process link of M6). The pipe (tp-ipc) is open
//! to the current user and SYSTEM only.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

use crate::auth::{client_proof, ct_eq, new_nonce, server_proof, valid_nonce};
use crate::link::{close_link, on_message, open_link, LinkCtx, LinkOptions};
use crate::svccore::{to_line, Core};
use crate::util::str_of;

pub(crate) use crate::link::{announce, response_line};
pub(crate) use tp_ipc::pipe::{bind, Listener};

/// The whole handshake must finish within this time.
const HANDSHAKE: Duration = Duration::from_secs(5);
/// A line before authentication is at most this long.
const PRE_AUTH_CAP: usize = 4096;
/// A line after authentication is at most this long.
const LINE_CAP: usize = 24 * 1024 * 1024;
/// After a failed accept, the next one waits this long.
const ACCEPT_RETRY: Duration = Duration::from_millis(250);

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
    tokio::spawn(write_loop(write_half, rx));
    let opts = LinkOptions { serves_net: true };
    let (ctx, _ready) = open_link(&core, tx, opts, true);
    core.log(&format!("engine link {} connected", ctx.link));
    read_loop(&ctx, &mut reader).await;
    close_link(&ctx);
    core.log(&format!("engine link {} closed", ctx.link));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::FEATURES;
    use crate::svccore::{test_core, test_pipe_name};
    use crate::util::lock;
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
}
