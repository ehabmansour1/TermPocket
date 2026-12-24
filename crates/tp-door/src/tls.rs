//! TLS and the WebSocket / HTTPS clients (m67 D7): one rustls `ClientConfig` (ring, TLS 1.2 + 1.3,
//! the Mozilla roots of webpki-roots, as Node trusts), WSS through tokio-rustls +
//! tokio-tungstenite with a hand-built handshake request, HTTPS through reqwest with the same
//! config (`http/1.1`, no redirects, no proxy).

use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::WebSocketStream;
use url::{Host, Url};

/// A relay (or local) WebSocket: plain TCP for `ws://`, TLS for `wss://`.
pub(crate) type WsClient = WebSocketStream<MaybeTls>;

/// Node `ws`'s default limits: 100 MiB per message and per frame.
const WS_MAX: usize = 100 * 1024 * 1024;

/// The transport under a [`WsClient`].
pub(crate) enum MaybeTls {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for MaybeTls {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            MaybeTls::Plain(s) => Pin::new(s).poll_read(cx, buf),
            MaybeTls::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for MaybeTls {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            MaybeTls::Plain(s) => Pin::new(s).poll_write(cx, buf),
            MaybeTls::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            MaybeTls::Plain(s) => Pin::new(s).poll_flush(cx),
            MaybeTls::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            MaybeTls::Plain(s) => Pin::new(s).poll_shutdown(cx),
            MaybeTls::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// The door's TLS client config. `extra_root` (a PEM file, `--test-extra-root`) adds trust
/// anchors for a test relay and needs the `test-knobs` feature.
pub(crate) fn client_config(extra_root: Option<&Path>) -> Result<Arc<ClientConfig>, String> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(file) = extra_root {
        add_extra_roots(&mut roots, file)?;
    }
    // ring has no post-quantum key exchange (hence the deprecation); relays speak classic TLS 1.2/1.3.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS setup failed: {e}"))?;
    let config = builder.with_root_certificates(roots).with_no_client_auth();
    Ok(Arc::new(config))
}

#[cfg(feature = "test-knobs")]
fn add_extra_roots(roots: &mut RootCertStore, file: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(file)
        .map_err(|e| format!("cannot read {}: {e}", file.display()))?;
    let certs = pem_certificates(&text);
    if certs.is_empty() {
        return Err(format!("{}: no certificate", file.display()));
    }
    for cert in certs {
        roots
            .add(rustls::pki_types::CertificateDer::from(cert))
            .map_err(|e| format!("{}: {e}", file.display()))?;
    }
    Ok(())
}

#[cfg(not(feature = "test-knobs"))]
fn add_extra_roots(_roots: &mut RootCertStore, file: &Path) -> Result<(), String> {
    Err(format!(
        "{}: an extra trust anchor needs a build with the test-knobs feature",
        file.display()
    ))
}

/// The DER bodies of every `CERTIFICATE` block of a PEM text.
#[cfg_attr(not(any(test, feature = "test-knobs")), allow(dead_code))]
fn pem_certificates(text: &str) -> Vec<Vec<u8>> {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(BEGIN) {
        let body = &rest[start + BEGIN.len()..];
        let Some(end) = body.find(END) else {
            break;
        };
        let b64: String = body[..end].chars().filter(|c| !c.is_whitespace()).collect();
        if let Ok(der) = STANDARD.decode(b64.as_bytes()) {
            out.push(der);
        }
        rest = &body[end + END.len()..];
    }
    out
}

/// `host[:port]` of a URL (the port only when it is not the scheme's default), as a `Host` header.
pub(crate) fn authority(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    }
}

/// A WebSocket handshake request with exactly the headers tungstenite requires (`Host` from the
/// URL authority unless `extra` sets one), plus `extra` in order. No extensions are offered.
pub(crate) fn ws_request(url: &Url, extra: &[(&str, String)]) -> Result<http::Request<()>, String> {
    let host = extra
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("host"))
        .map_or_else(|| authority(url), |(_, v)| v.clone());
    let mut builder = http::Request::builder()
        .method("GET")
        .uri(url.as_str())
        .header("Host", host)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header(
            "Sec-WebSocket-Key",
            tungstenite::handshake::client::generate_key(),
        );
    for (k, v) in extra {
        if !k.eq_ignore_ascii_case("host") {
            builder = builder.header(*k, v.as_str());
        }
    }
    builder.body(()).map_err(|e| format!("bad request: {e}"))
}

/// Why a WebSocket connection failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WsConnErr {
    /// The server answered the upgrade with this HTTP status.
    Refused(u16),
    /// The whole connect + handshake took longer than the timeout.
    Timeout,
    /// Anything else (DNS, TCP, TLS, protocol), as text.
    Other(String),
}

impl WsConnErr {
    pub(crate) fn text(&self) -> String {
        match self {
            WsConnErr::Refused(code) => format!("Unexpected server response: {code}"),
            WsConnErr::Timeout => "Opening handshake has timed out".to_string(),
            WsConnErr::Other(e) => e.clone(),
        }
    }
}

/// Connects (TCP, TLS for wss with SNI = the URL host) and runs the handshake, all within
/// `timeout`.
pub(crate) async fn connect_ws(
    url: &Url,
    req: http::Request<()>,
    cfg: &Arc<ClientConfig>,
    timeout: Duration,
) -> Result<WsClient, String> {
    connect_ws_full(url, req, cfg, timeout)
        .await
        .map_err(|e| e.text())
}

/// [`connect_ws`] with the failure kind.
pub(crate) async fn connect_ws_full(
    url: &Url,
    req: http::Request<()>,
    cfg: &Arc<ClientConfig>,
    timeout: Duration,
) -> Result<WsClient, WsConnErr> {
    match tokio::time::timeout(timeout, connect_inner(url, req, cfg)).await {
        Ok(result) => result,
        Err(_) => Err(WsConnErr::Timeout),
    }
}

async fn connect_inner(
    url: &Url,
    req: http::Request<()>,
    cfg: &Arc<ClientConfig>,
) -> Result<WsClient, WsConnErr> {
    let secure = match url.scheme() {
        "wss" => true,
        "ws" => false,
        other => return Err(WsConnErr::Other(format!("unsupported scheme {other}"))),
    };
    let port = url
        .port_or_known_default()
        .unwrap_or(if secure { 443 } else { 80 });
    let tcp = match url.host() {
        Some(Host::Domain(d)) => TcpStream::connect((d, port)).await,
        Some(Host::Ipv4(ip)) => TcpStream::connect((ip, port)).await,
        Some(Host::Ipv6(ip)) => TcpStream::connect((ip, port)).await,
        None => return Err(WsConnErr::Other("no host in the URL".to_string())),
    };
    let tcp = tcp.map_err(|e| WsConnErr::Other(io_text(&e)))?;
    let _ = tcp.set_nodelay(true);
    let stream = if secure {
        let name = server_name(url)?;
        let connector = tokio_rustls::TlsConnector::from(Arc::clone(cfg));
        let tls = connector
            .connect(name, tcp)
            .await
            .map_err(|e| WsConnErr::Other(io_text(&e)))?;
        MaybeTls::Tls(Box::new(tls))
    } else {
        MaybeTls::Plain(tcp)
    };
    let config = WebSocketConfig::default()
        .max_message_size(Some(WS_MAX))
        .max_frame_size(Some(WS_MAX));
    match tokio_tungstenite::client_async_with_config(req, stream, Some(config)).await {
        Ok((ws, _response)) => Ok(ws),
        Err(tungstenite::Error::Http(response)) => {
            Err(WsConnErr::Refused(response.status().as_u16()))
        }
        Err(e) => Err(WsConnErr::Other(e.to_string())),
    }
}

fn server_name(url: &Url) -> Result<ServerName<'static>, WsConnErr> {
    match url.host() {
        Some(Host::Domain(d)) => ServerName::try_from(d.to_string())
            .map_err(|e| WsConnErr::Other(format!("bad server name: {e}"))),
        Some(Host::Ipv4(ip)) => Ok(ServerName::IpAddress(std::net::IpAddr::V4(ip).into())),
        Some(Host::Ipv6(ip)) => Ok(ServerName::IpAddress(std::net::IpAddr::V6(ip).into())),
        None => Err(WsConnErr::Other("no host in the URL".to_string())),
    }
}

/// An I/O error as Node words the common ones (`connect ECONNREFUSED`), else its text.
pub(crate) fn io_text(e: &io::Error) -> String {
    match io_code(e) {
        Some(code) => format!("connect {code}"),
        None => e.to_string(),
    }
}

/// Node's error code for the common connection failures (`ECONNREFUSED`, …).
pub(crate) fn io_code(e: &io::Error) -> Option<&'static str> {
    match e.kind() {
        io::ErrorKind::ConnectionRefused => Some("ECONNREFUSED"),
        io::ErrorKind::ConnectionReset => Some("ECONNRESET"),
        io::ErrorKind::TimedOut => Some("ETIMEDOUT"),
        io::ErrorKind::ConnectionAborted => Some("ECONNABORTED"),
        _ => None,
    }
}

/// The HTTPS client of the door (`/healthz` probes, `/sync/v1`): the same TLS config with
/// `http/1.1` ALPN, no redirects, no proxy.
pub(crate) fn http_client(cfg: &Arc<ClientConfig>) -> Result<reqwest::Client, String> {
    let mut tls: ClientConfig = (**cfg).clone();
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|e| format!("HTTPS client setup failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_config_uses_ring_and_the_mozilla_roots() {
        let cfg = client_config(None).unwrap();
        assert!(cfg.alpn_protocols.is_empty(), "no ALPN on WebSockets");
        assert!(!webpki_roots::TLS_SERVER_ROOTS.is_empty());
        let suites = &cfg.crypto_provider().cipher_suites;
        let has = |v: rustls::ProtocolVersion| suites.iter().any(|s| s.version().version == v);
        assert!(has(rustls::ProtocolVersion::TLSv1_3));
        assert!(has(rustls::ProtocolVersion::TLSv1_2));
        assert!(http_client(&cfg).is_ok());
    }

    #[cfg(not(feature = "test-knobs"))]
    #[test]
    fn an_extra_root_needs_the_feature() {
        let e = client_config(Some(Path::new("ca.pem"))).unwrap_err();
        assert!(e.contains("test-knobs"));
    }

    #[test]
    fn pem_blocks() {
        let pem = "junk\n-----BEGIN CERTIFICATE-----\nAAEC\nAw==\n-----END CERTIFICATE-----\n\
                   -----BEGIN CERTIFICATE-----\n/w==\n-----END CERTIFICATE-----\n";
        assert_eq!(pem_certificates(pem), vec![vec![0, 1, 2, 3], vec![255]]);
        assert!(pem_certificates("none").is_empty());
    }

    #[test]
    fn handshake_requests_are_built_by_hand() {
        let url = Url::parse("wss://pc.example.com:8443/agent?m=01ABCDEFGH").unwrap();
        let auth = ("Authorization", "Bearer k".to_string());
        let req = ws_request(&url, &[auth]).unwrap();
        assert_eq!(
            req.uri().to_string(),
            "wss://pc.example.com:8443/agent?m=01ABCDEFGH"
        );
        let h = req.headers();
        assert_eq!(h["host"], "pc.example.com:8443");
        assert_eq!(h["connection"], "Upgrade");
        assert_eq!(h["upgrade"], "websocket");
        assert_eq!(h["sec-websocket-version"], "13");
        assert_eq!(h["sec-websocket-key"].len(), 24);
        assert_eq!(h["authorization"], "Bearer k");
        assert!(h.get("sec-websocket-extensions").is_none());
        let url = Url::parse("ws://127.0.0.1:9/ws").unwrap();
        let host = ("Host", "pc.example.com".to_string());
        let req = ws_request(&url, &[host]).unwrap();
        assert_eq!(req.headers().get_all("host").iter().count(), 1);
        assert_eq!(req.headers()["host"], "pc.example.com");
        let url = Url::parse("wss://pc.example.com:443/x").unwrap();
        assert_eq!(authority(&url), "pc.example.com");
        let url = Url::parse("ws://[::1]:8080/x").unwrap();
        assert_eq!(authority(&url), "[::1]:8080");
    }
}
