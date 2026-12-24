//! The static PWA (m67 §6.2; server.js `serveStatic`): `decodeURIComponent` of the pathname,
//! segments that cannot leave the root or reach dotfiles, the MIME table, revalidation for the
//! PWA's entry files, a weak ETag and streamed bodies.

use std::path::Path;
use std::time::UNIX_EPOCH;

use bytes::Bytes;
use futures_util::StreamExt;
use http::{HeaderMap, Response};
use http_body_util::{BodyExt, StreamBody};
use hyper::body::Frame;
use percent_encoding::percent_decode_str;
use tokio_util::io::ReaderStream;

use crate::http::{base_headers, full, response, send_text, Body};
use crate::log::Log;
use crate::peer::node_header;

const TEXT: &str = "text/plain; charset=utf-8";

/// server.js `MIME`.
const MIME: [(&str, &str); 20] = [
    (".html", "text/html; charset=utf-8"),
    (".htm", "text/html; charset=utf-8"),
    (".js", "text/javascript; charset=utf-8"),
    (".mjs", "text/javascript; charset=utf-8"),
    (".css", "text/css; charset=utf-8"),
    (".json", "application/json; charset=utf-8"),
    (".map", "application/json; charset=utf-8"),
    (".webmanifest", "application/manifest+json; charset=utf-8"),
    (".svg", "image/svg+xml"),
    (".png", "image/png"),
    (".jpg", "image/jpeg"),
    (".jpeg", "image/jpeg"),
    (".gif", "image/gif"),
    (".webp", "image/webp"),
    (".ico", "image/x-icon"),
    (".woff", "font/woff"),
    (".woff2", "font/woff2"),
    (".ttf", "font/ttf"),
    (".txt", "text/plain; charset=utf-8"),
    (".wasm", "application/wasm"),
];
/// Always revalidated, so PWA updates are picked up promptly.
const NO_CACHE_FILES: [&str; 3] = ["index.html", "sw.js", "manifest.webmanifest"];
/// Rarely-changing folders a browser may keep for a day.
const LONG_CACHE_DIRS: [&str; 2] = ["vendor", "icons"];

/// `decodeURIComponent`: `None` for a `%` without two hex digits or bytes that are not UTF-8.
pub(crate) fn decode_component(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = b.get(i + 1..i + 3)?;
            if !hex.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    let decoded = percent_decode_str(s).decode_utf8().ok()?;
    Some(decoded.into_owned())
}

/// The segments of a decoded path (`/` and `\` both separate); `None` when one is `..`, starts
/// with `.` or contains `:`.
pub(crate) fn segments(rel: &str) -> Option<Vec<&str>> {
    let segs: Vec<&str> = rel.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
    let bad = |s: &&str| *s == ".." || s.starts_with('.') || s.contains(':');
    if segs.iter().any(bad) {
        return None;
    }
    Some(segs)
}

/// The MIME type of a file name (`path.extname`, lower-cased).
pub(crate) fn mime(base: &str) -> &'static str {
    let ext = match base.rfind('.') {
        Some(i) if i > 0 => base[i..].to_ascii_lowercase(),
        _ => String::new(),
    };
    let found = MIME.iter().find(|(e, _)| *e == ext);
    found.map_or("application/octet-stream", |(_, t)| t)
}

/// `Cache-Control` of a file: a day for `vendor/` and `icons/` (not the entry files).
pub(crate) fn cache_control(first: &str, base: &str) -> &'static str {
    if !NO_CACHE_FILES.contains(&base) && LONG_CACHE_DIRS.contains(&first) {
        "public, max-age=86400"
    } else {
        "no-cache"
    }
}

/// `W/"<size hex>-<floor(mtime ms) hex>"`.
pub(crate) fn etag(size: u64, mtime_ms: u64) -> String {
    format!("W/\"{size:x}-{mtime_ms:x}\"")
}

/// A GET or HEAD (`head`) of `pathname` under `root`.
pub(crate) async fn serve(
    root: &Path,
    head: bool,
    pathname: &str,
    headers: &HeaderMap,
    log: &Log,
) -> Response<Body> {
    let Some(mut rel) = decode_component(pathname) else {
        return send_text(head, 400, "Bad Request", TEXT, &[]);
    };
    if rel.contains('\0') {
        return send_text(head, 400, "Bad Request", TEXT, &[]);
    }
    if rel.ends_with('/') {
        rel.push_str("index.html");
    }
    let Some(segs) = segments(&rel) else {
        return send_text(head, 404, "Not Found", TEXT, &[]);
    };
    let (Some(first), Some(base)) = (segs.first(), segs.last()) else {
        return send_text(head, 404, "Not Found", TEXT, &[]);
    };
    let mut file = root.to_path_buf();
    for s in &segs {
        file.push(s);
    }
    let meta = match tokio::fs::metadata(&file).await {
        Ok(m) if m.is_file() => m,
        _ => return send_text(head, 404, "Not Found", TEXT, &[]),
    };
    let modified = meta.modified().ok();
    let since = modified.and_then(|t| t.duration_since(UNIX_EPOCH).ok());
    let mtime_ms = since.map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let tag = etag(meta.len(), mtime_ms);
    let mut h = base_headers();
    h.push(("Content-Type", mime(base).to_string()));
    h.push(("Cache-Control", cache_control(first, base).to_string()));
    h.push(("ETag", tag.clone()));
    if let Some(t) = modified {
        h.push(("Last-Modified", httpdate::fmt_http_date(t)));
    }
    if *base == "sw.js" {
        h.push(("Service-Worker-Allowed", "/".to_string()));
    }
    if node_header(headers, "if-none-match").as_deref() == Some(tag.as_str()) {
        return response(304, &h, full(Bytes::new()));
    }
    h.push(("Content-Length", meta.len().to_string()));
    if head {
        return response(200, &h, full(Bytes::new()));
    }
    let f = match tokio::fs::File::open(&file).await {
        Ok(f) => f,
        Err(e) => {
            log.warn(&format!("http: read {} failed: {e}", segs.join("/")));
            return send_text(head, 404, "Not Found", TEXT, &[]);
        }
    };
    let stream = ReaderStream::new(f).map(|r| r.map(Frame::data));
    response(200, &h, StreamBody::new(stream).boxed_unsync())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_types_and_tags() {
        assert_eq!(decode_component("/a%20b").as_deref(), Some("/a b"));
        assert_eq!(decode_component("/%2e%2E/x").as_deref(), Some("/../x"));
        assert_eq!(decode_component("/a%2"), None);
        assert_eq!(decode_component("/a%zz"), None);
        assert_eq!(decode_component("/%ff"), None);
        assert_eq!(decode_component("/%c3%a9").as_deref(), Some("/é"));
        assert_eq!(segments("/a//b\\c"), Some(vec!["a", "b", "c"]));
        assert_eq!(segments("/a/../b"), None);
        assert_eq!(segments("/.git/x"), None);
        assert_eq!(segments("/c:/x"), None);
        assert_eq!(mime("app.JS"), "text/javascript; charset=utf-8");
        assert_eq!(mime("x.tar.gz"), "application/octet-stream");
        assert_eq!(mime("README"), "application/octet-stream");
        assert_eq!(cache_control("vendor", "x.js"), "public, max-age=86400");
        assert_eq!(cache_control("icons", "sw.js"), "no-cache");
        assert_eq!(cache_control("app.js", "app.js"), "no-cache");
        assert_eq!(etag(255, 4096), "W/\"ff-1000\"");
    }

    #[test]
    fn files_are_served_with_their_headers() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = std::env::temp_dir().join(format!("tp-door-statics-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("vendor")).unwrap();
        std::fs::write(dir.join("index.html"), b"<p>hi</p>").unwrap();
        std::fs::write(dir.join("vendor").join("x.js"), b"1").unwrap();
        let log = Log::new(std::sync::Arc::new(|_: &str| {}));
        rt.block_on(async {
            let none = HeaderMap::new();
            let r = serve(&dir, false, "/", &none, &log).await;
            assert_eq!(r.status(), 200);
            assert_eq!(r.headers()["content-type"], "text/html; charset=utf-8");
            assert_eq!(r.headers()["cache-control"], "no-cache");
            assert_eq!(r.headers()["content-length"], "9");
            let tag = r.headers()["etag"].clone();
            let body = r.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(&body[..], b"<p>hi</p>");
            let mut again = HeaderMap::new();
            again.insert("if-none-match", tag);
            let r = serve(&dir, false, "/index.html", &again, &log).await;
            assert_eq!(r.status(), 304);
            let r = serve(&dir, true, "/vendor/x.js", &none, &log).await;
            assert_eq!(r.headers()["cache-control"], "public, max-age=86400");
            let cases = [
                ("/vendor", 404),
                ("/nope.js", 404),
                ("/%zz", 400),
                ("/a%00b", 400),
            ];
            for (path, status) in cases {
                let r = serve(&dir, false, path, &none, &log).await;
                assert_eq!(r.status(), status, "{path}");
            }
        });
        let _ = std::fs::remove_dir_all(&dir);
    }
}
