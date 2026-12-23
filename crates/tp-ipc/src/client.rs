//! The client side of the terminal-host handshake (PROTOCOL.md §7.1, §10.18):
//!
//! ```text
//! C→H {"op":"hello","nonce":cn[,"want":2]}
//! H→C {"t":"hello","nonce":sn,"proof":Ph,"pid":p,"protocol":1|2}   Ph is checked before auth
//! C→H {"op":"auth","proof":Pc}
//! H→C {"t":"ready",…}
//! ```
//!
//! The handshake reads byte by byte, so nothing after the `ready` line is consumed: the caller
//! gets the raw stream with the following events still unread.

use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::auth::{ct_eq, new_nonce, proof, valid_nonce, CLIENT_LABEL, HOST_LABEL};
use crate::frame::{LINE_CAP, PREAUTH_CAP};
use crate::pipe::{connect, ConnErr, Stream};

/// An authenticated connection.
pub struct Session {
    /// 1, or 2 when the client asked for it and the host is a ptyd.
    pub protocol: u8,
    /// The host's `ready` line.
    pub ready: Value,
    pub stream: Stream,
}

/// Why the handshake failed (ENOHOST / EAUTH / ETIMEDOUT / ECLOSED / EIO).
#[derive(Debug, PartialEq, Eq)]
pub enum ClientErr {
    NoHost,
    /// The host's proof was wrong (someone else owns the pipe), or it refused ours.
    Auth,
    Timeout,
    Closed,
    Io(String),
}

impl ClientErr {
    /// The error code used in logs and by the services (`ENOHOST`, `EAUTH`, …).
    pub fn code(&self) -> &'static str {
        match self {
            ClientErr::NoHost => "ENOHOST",
            ClientErr::Auth => "EAUTH",
            ClientErr::Timeout => "ETIMEDOUT",
            ClientErr::Closed => "ECLOSED",
            ClientErr::Io(_) => "EIO",
        }
    }
}

impl std::fmt::Display for ClientErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientErr::NoHost => write!(f, "ENOHOST: no terminal host on the pipe"),
            ClientErr::Auth => write!(f, "EAUTH: the terminal host failed authentication"),
            ClientErr::Timeout => write!(f, "ETIMEDOUT: the terminal host did not answer"),
            ClientErr::Closed => write!(f, "ECLOSED: the terminal host closed the connection"),
            ClientErr::Io(e) => write!(f, "EIO: {e}"),
        }
    }
}

/// Connects to `name` and authenticates with `secret`. `want` ≥ 2 asks for protocol 2. The whole
/// exchange must finish within `timeout_ms`.
pub async fn handshake(
    name: &str,
    secret: &str,
    want: u8,
    timeout_ms: u64,
) -> Result<Session, ClientErr> {
    let exchange = run(name, secret, want, timeout_ms);
    match tokio::time::timeout(Duration::from_millis(timeout_ms), exchange).await {
        Ok(result) => result,
        Err(_) => Err(ClientErr::Timeout),
    }
}

async fn run(name: &str, secret: &str, want: u8, timeout_ms: u64) -> Result<Session, ClientErr> {
    let mut stream = match connect(name, timeout_ms).await {
        Ok(stream) => stream,
        Err(ConnErr::NoHost) => return Err(ClientErr::NoHost),
        Err(ConnErr::Timeout) => return Err(ClientErr::Timeout),
        Err(ConnErr::Io(e)) => return Err(ClientErr::Io(e)),
    };
    let cn = new_nonce().map_err(ClientErr::Io)?;
    let hello = if want >= 2 {
        format!("{{\"op\":\"hello\",\"nonce\":\"{cn}\",\"want\":{want}}}\n")
    } else {
        format!("{{\"op\":\"hello\",\"nonce\":\"{cn}\"}}\n")
    };
    write(&mut stream, &hello).await?;
    let reply = read_json(&mut stream, PREAUTH_CAP).await?;
    let sn = reply
        .get("nonce")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let got = reply
        .get("proof")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let is_hello = reply.get("t").and_then(Value::as_str) == Some("hello");
    if !is_hello || !valid_nonce(sn) || !ct_eq(got, &proof(secret, HOST_LABEL, &cn, sn)) {
        return Err(ClientErr::Auth);
    }
    let protocol = match reply.get("protocol").and_then(Value::as_u64) {
        Some(p) if p >= 2 && want >= 2 => 2,
        _ => 1,
    };
    let ours = proof(secret, CLIENT_LABEL, sn, &cn);
    write(
        &mut stream,
        &format!("{{\"op\":\"auth\",\"proof\":\"{ours}\"}}\n"),
    )
    .await?;
    let ready = match read_json(&mut stream, LINE_CAP).await {
        Ok(v) => v,
        // A host that refuses the proof closes the connection.
        Err(ClientErr::Closed) => return Err(ClientErr::Auth),
        Err(e) => return Err(e),
    };
    if ready.get("t").and_then(Value::as_str) != Some("ready") {
        return Err(ClientErr::Io("expected the ready line".to_string()));
    }
    Ok(Session {
        protocol,
        ready,
        stream,
    })
}

async fn write(stream: &mut Stream, line: &str) -> Result<(), ClientErr> {
    if let Err(e) = stream.write_all(line.as_bytes()).await {
        return Err(io_err(&e));
    }
    if let Err(e) = stream.flush().await {
        return Err(io_err(&e));
    }
    Ok(())
}

fn io_err(e: &std::io::Error) -> ClientErr {
    match e.kind() {
        std::io::ErrorKind::BrokenPipe
        | std::io::ErrorKind::ConnectionReset
        | std::io::ErrorKind::UnexpectedEof => ClientErr::Closed,
        _ => ClientErr::Io(e.to_string()),
    }
}

/// One non-blank JSON line, read byte by byte (nothing beyond it is consumed).
async fn read_json(stream: &mut Stream, cap: usize) -> Result<Value, ClientErr> {
    loop {
        let mut line = Vec::new();
        loop {
            let byte = match stream.read_u8().await {
                Ok(b) => b,
                Err(e) => return Err(io_err(&e)),
            };
            if byte == b'\n' {
                break;
            }
            if line.len() >= cap {
                return Err(ClientErr::Io("line too long".to_string()));
            }
            line.push(byte);
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let text = String::from_utf8_lossy(&line);
        let text = crate::frame::scrub_lone_surrogates(text.trim_end_matches('\r'));
        return match serde_json::from_str::<Value>(&text) {
            Ok(v) if v.is_object() => Ok(v),
            _ => Err(ClientErr::Io("the host sent a malformed line".to_string())),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::read_line;
    use tokio::io::BufReader;

    fn pipe_name(n: u32) -> String {
        let pid = std::process::id();
        if cfg!(windows) {
            return format!(r"\\.\pipe\termpocket-ipc-client-test-{pid}-{n}");
        }
        let dir = std::env::temp_dir();
        let file = dir.join(format!("tp-ipc-client-{pid}-{n}.sock"));
        file.to_string_lossy().into_owned()
    }

    /// A minimal host: answers hello with `secret_used`, accepts any auth, sends ready and one
    /// event in the same write.
    async fn fake_host(mut listener: crate::pipe::Listener, secret_used: &'static str) {
        let s = listener.accept().await.unwrap();
        let (r, mut w) = tokio::io::split(s);
        let mut r = BufReader::new(r);
        let hello = read_line(&mut r, PREAUTH_CAP).await.unwrap().unwrap();
        let hello: Value = serde_json::from_str(&hello).unwrap();
        let cn = hello["nonce"].as_str().unwrap().to_string();
        let protocol = if hello.get("want").is_some() { 2 } else { 1 };
        let sn = new_nonce().unwrap();
        let ph = proof(secret_used, HOST_LABEL, &cn, &sn);
        let line = format!(
            "{{\"t\":\"hello\",\"nonce\":\"{sn}\",\"proof\":\"{ph}\",\"pid\":1,\"protocol\":{protocol}}}\n"
        );
        w.write_all(line.as_bytes()).await.unwrap();
        let Ok(Some(auth)) = read_line(&mut r, PREAUTH_CAP).await else {
            return;
        };
        let auth: Value = serde_json::from_str(&auth).unwrap();
        let want = proof(secret_used, CLIENT_LABEL, &sn, &cn);
        if auth["proof"] != want.as_str() {
            return;
        }
        let rest = "{\"t\":\"ready\",\"sessions\":[]}\n{\"t\":\"evt\",\"ev\":\"x\"}\n";
        w.write_all(rest.as_bytes()).await.unwrap();
        w.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    #[test]
    fn handshake_keeps_the_following_events() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let name = pipe_name(1);
            let listener = crate::pipe::bind(&name).unwrap();
            let host = tokio::spawn(fake_host(listener, "s3cret"));
            let session = handshake(&name, "s3cret", 2, 3000).await.unwrap();
            assert_eq!(session.protocol, 2);
            assert_eq!(session.ready["t"], "ready");
            let mut r = BufReader::new(session.stream);
            let next = read_line(&mut r, LINE_CAP).await.unwrap().unwrap();
            assert_eq!(next, "{\"t\":\"evt\",\"ev\":\"x\"}");
            host.await.unwrap();
        });
    }

    #[test]
    fn a_forged_host_is_refused() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let name = pipe_name(2);
            let listener = crate::pipe::bind(&name).unwrap();
            let host = tokio::spawn(fake_host(listener, "someone-else"));
            let got = handshake(&name, "s3cret", 1, 3000).await;
            assert_eq!(got.err().map(|e| e.code()), Some("EAUTH"));
            host.await.unwrap();
            let none = handshake(&pipe_name(3), "s3cret", 1, 500).await;
            assert_eq!(none.err().map(|e| e.code()), Some("ENOHOST"));
        });
    }
}
