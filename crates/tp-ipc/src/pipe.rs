//! Local transport: Windows named pipes with a per-user DACL (`D:P(A;;GA;;;<user>)(A;;GA;;;SY)`),
//! `first_pipe_instance` and `reject_remote_clients`; Unix sockets with mode 0600 and a stale
//! socket probe.
//!
//! [`bind`] and [`connect`] must run inside a tokio runtime (named pipes and sockets register
//! with its reactor).

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

#[cfg(windows)]
pub use crate::util::win::SecAttr;

/// One connection, either side.
pub enum Stream {
    #[cfg(windows)]
    Server(tokio::net::windows::named_pipe::NamedPipeServer),
    #[cfg(windows)]
    Client(tokio::net::windows::named_pipe::NamedPipeClient),
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(windows)]
            Stream::Server(s) => Pin::new(s).poll_read(cx, buf),
            #[cfg(windows)]
            Stream::Client(s) => Pin::new(s).poll_read(cx, buf),
            #[cfg(unix)]
            Stream::Unix(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            #[cfg(windows)]
            Stream::Server(s) => Pin::new(s).poll_write(cx, buf),
            #[cfg(windows)]
            Stream::Client(s) => Pin::new(s).poll_write(cx, buf),
            #[cfg(unix)]
            Stream::Unix(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(windows)]
            Stream::Server(s) => Pin::new(s).poll_flush(cx),
            #[cfg(windows)]
            Stream::Client(s) => Pin::new(s).poll_flush(cx),
            #[cfg(unix)]
            Stream::Unix(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(windows)]
            Stream::Server(s) => Pin::new(s).poll_shutdown(cx),
            #[cfg(windows)]
            Stream::Client(s) => Pin::new(s).poll_shutdown(cx),
            #[cfg(unix)]
            Stream::Unix(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Why [`connect`] failed.
#[derive(Debug, PartialEq, Eq)]
pub enum ConnErr {
    /// Nobody listens on that name.
    NoHost,
    /// Every instance stayed busy (or the connect hung) until the timeout.
    Timeout,
    Io(String),
}

impl std::fmt::Display for ConnErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnErr::NoHost => write!(f, "no host listens on the pipe"),
            ConnErr::Timeout => write!(f, "timed out"),
            ConnErr::Io(e) => write!(f, "{e}"),
        }
    }
}

/// The listening pipe: the instance that waits for the next client.
#[cfg(windows)]
pub struct Listener {
    name: String,
    attrs: SecAttr,
    next: Option<tokio::net::windows::named_pipe::NamedPipeServer>,
}

/// The listening socket; the socket file is removed when it is dropped.
#[cfg(unix)]
pub struct Listener {
    inner: tokio::net::UnixListener,
    path: std::path::PathBuf,
}

/// `D:P(A;;GA;;;<user SID>)(A;;GA;;;SY)`: the current user and SYSTEM only.
#[cfg(windows)]
pub fn security_attributes_for_user() -> Result<SecAttr, String> {
    let sid = crate::util::user_sid()?;
    SecAttr::from_sddl(&format!("D:P(A;;GA;;;{sid})(A;;GA;;;SY)"))
}

/// Creates one pipe instance with the user-only DACL.
#[cfg(windows)]
fn create_instance(
    name: &str,
    attrs: &SecAttr,
    first: bool,
) -> io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let mut options = ServerOptions::new();
    options.first_pipe_instance(first);
    options.reject_remote_clients(true);
    let mut sa = attrs.attributes();
    // SAFETY: `sa` and the descriptor it points to (owned by `attrs`) outlive the call.
    unsafe { options.create_with_security_attributes_raw(name, std::ptr::addr_of_mut!(sa).cast()) }
}

/// Creates the first instance of the pipe. Fails with "… is in use" when any other process holds
/// the name.
#[cfg(windows)]
pub fn bind(name: &str) -> Result<Listener, String> {
    let attrs = security_attributes_for_user()?;
    let first = match create_instance(name, &attrs, true) {
        Ok(server) => server,
        Err(e) => return Err(format!("the pipe {name} is in use: {e}")),
    };
    Ok(Listener {
        name: name.to_string(),
        attrs,
        next: Some(first),
    })
}

/// Binds the socket (0600). A stale socket file is removed; a live one means another host.
#[cfg(unix)]
pub fn bind(name: &str) -> Result<Listener, String> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};

    let path = std::path::Path::new(name);
    if std::fs::symlink_metadata(path).is_ok() {
        if UnixStream::connect(path).is_ok() {
            return Err(format!("the pipe {name} is in use"));
        }
        if let Err(e) = std::fs::remove_file(path) {
            return Err(format!("could not remove the stale socket {name}: {e}"));
        }
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let listener = match UnixListener::bind(path) {
        Ok(listener) => listener,
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            return Err(format!("the pipe {name} is in use: {e}"));
        }
        Err(e) => return Err(format!("could not listen on {name}: {e}")),
    };
    let private = std::fs::Permissions::from_mode(0o600);
    if let Err(e) = std::fs::set_permissions(path, private) {
        let _ = std::fs::remove_file(path);
        return Err(format!("could not protect {name}: {e}"));
    }
    if let Err(e) = listener.set_nonblocking(true) {
        return Err(format!("could not listen on {name}: {e}"));
    }
    match tokio::net::UnixListener::from_std(listener) {
        Ok(inner) => Ok(Listener {
            inner,
            path: path.to_path_buf(),
        }),
        Err(e) => Err(format!("could not listen on {name}: {e}")),
    }
}

#[cfg(windows)]
impl Listener {
    /// Waits for the next client. The following instance is created right after a client
    /// connects, so a client rarely finds the name missing; when that creation fails, the next
    /// call retries it (and reports the error if it fails again).
    pub async fn accept(&mut self) -> Result<Stream, String> {
        let server = match self.next.take() {
            Some(server) => server,
            None => match create_instance(&self.name, &self.attrs, false) {
                Ok(server) => server,
                Err(e) => return Err(format!("could not create a pipe instance: {e}")),
            },
        };
        let connected = server.connect().await;
        self.next = create_instance(&self.name, &self.attrs, false).ok();
        match connected {
            Ok(()) => Ok(Stream::Server(server)),
            Err(e) => Err(format!("a pipe client could not connect: {e}")),
        }
    }
}

#[cfg(unix)]
impl Listener {
    /// Waits for the next client.
    pub async fn accept(&mut self) -> Result<Stream, String> {
        match self.inner.accept().await {
            Ok((stream, _)) => Ok(Stream::Unix(stream)),
            Err(e) => Err(format!("a pipe client could not connect: {e}")),
        }
    }
}

#[cfg(unix)]
impl Drop for Listener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Connects to a pipe or socket, waiting while every instance is busy, for at most `timeout_ms`.
#[cfg(windows)]
pub async fn connect(name: &str, timeout_ms: u64) -> Result<Stream, ConnErr> {
    use std::time::{Duration, Instant};
    use tokio::net::windows::named_pipe::ClientOptions;

    // ERROR_PIPE_BUSY
    const PIPE_BUSY: i32 = 231;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        match ClientOptions::new().open(name) {
            Ok(client) => return Ok(Stream::Client(client)),
            Err(e) if e.raw_os_error() == Some(PIPE_BUSY) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(ConnErr::NoHost),
            Err(e) => return Err(ConnErr::Io(e.to_string())),
        }
        if Instant::now() >= deadline {
            return Err(ConnErr::Timeout);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(unix)]
pub async fn connect(name: &str, timeout_ms: u64) -> Result<Stream, ConnErr> {
    use std::time::Duration;

    let attempt = tokio::net::UnixStream::connect(name);
    match tokio::time::timeout(Duration::from_millis(timeout_ms), attempt).await {
        Ok(Ok(stream)) => Ok(Stream::Unix(stream)),
        Ok(Err(e)) => match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => Err(ConnErr::NoHost),
            _ => Err(ConnErr::Io(e.to_string())),
        },
        Err(_) => Err(ConnErr::Timeout),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn name(n: u32) -> String {
        let pid = std::process::id();
        if cfg!(windows) {
            return format!(r"\\.\pipe\termpocket-ipc-test-{pid}-{n}");
        }
        let dir = std::env::temp_dir();
        dir.join(format!("tp-ipc-test-{pid}-{n}.sock"))
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn bind_twice_fails_and_clients_connect() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let pipe = name(1);
            let mut listener = bind(&pipe).unwrap();
            let second = bind(&pipe);
            assert!(second.err().unwrap().contains("in use"));
            let server = tokio::spawn(async move {
                // The second bind's "in use" probe may have connected and closed: skip it.
                loop {
                    let mut s = listener.accept().await.unwrap();
                    let mut buf = [0u8; 5];
                    if s.read_exact(&mut buf).await.is_err() {
                        continue;
                    }
                    s.write_all(&buf).await.unwrap();
                    s.flush().await.unwrap();
                    break;
                }
                listener
            });
            let mut c = connect(&pipe, 2000).await.unwrap();
            c.write_all(b"hello").await.unwrap();
            let mut back = [0u8; 5];
            c.read_exact(&mut back).await.unwrap();
            assert_eq!(&back, b"hello");
            drop(server.await.unwrap());
            assert_eq!(connect(&name(2), 500).await.err(), Some(ConnErr::NoHost));
        });
    }
}
