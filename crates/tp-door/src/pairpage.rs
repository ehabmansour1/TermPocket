//! The managed `/pair` page (m67 §6.10; pairing.js `renderPage`, `qrSvg`): the code, its QR link
//! and the fixed notes, everything HTML-escaped. The QR modules may differ from Node's (another
//! encoder may pick another mask); the text, the link and the structure are the same.

use qrcode::{Color, EcLevel, QrCode};
use serde_json::Value;

use crate::log::local_hhmm;

/// `Content-Security-Policy` of the page.
pub(crate) const PAIR_CSP: &str =
    "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; \
                                   form-action 'none'; frame-ancestors 'none'";

/// What the page shows besides the session.
pub(crate) struct PageEnv {
    pub legacy_enabled: bool,
    /// `http://<LAN address>:<port>` when the door listens on every interface.
    pub lan_urls: Vec<String>,
    /// relay.json names a relay older than 1.1.
    pub relay_old: bool,
    /// Now, for a session without `expiresAt`.
    pub now: u64,
}

/// pairing.js `escapeHtml`.
pub(crate) fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// The QR code of `text` as an SVG (EC level M, 4-module quiet zone, 280×280); `""` on failure.
pub(crate) fn qr_svg(text: &str) -> String {
    let Ok(code) = QrCode::with_error_correction_level(text.as_bytes(), EcLevel::M) else {
        return String::new();
    };
    let n = code.width();
    let colors = code.to_colors();
    let quiet = 4;
    let size = n + quiet * 2;
    let mut d = String::new();
    for r in 0..n {
        for c in 0..n {
            if colors.get(r * n + c) == Some(&Color::Dark) {
                d.push_str(&format!("M{} {}h1v1h-1z", c + quiet, r + quiet));
            }
        }
    }
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {size} {size}\" \
         shape-rendering=\"crispEdges\" width=\"280\" height=\"280\"><rect width=\"{size}\" \
         height=\"{size}\" fill=\"#fff\"/><path d=\"{d}\" fill=\"#000\"/></svg>"
    )
}

fn route_label(kind: &str) -> &str {
    match kind {
        "relay" => "Relay",
        "tailscale" => "Tailscale",
        "manual" => "Address",
        other => other,
    }
}

const STYLE: &str = "<style>
  :root{color-scheme:dark light}
  body{margin:0;font:16px/1.5 system-ui,sans-serif;background:#111418;color:#e8eaed;display:flex;justify-content:center}
  main{max-width:560px;padding:24px 16px}
  h1{font-size:22px;margin:0 0 8px}
  .code{font:600 40px/1.2 ui-monospace,SFMono-Regular,Consolas,monospace;letter-spacing:.08em;margin:12px 0;user-select:all}
  .qr{background:#fff;padding:12px;border-radius:12px;display:inline-block;margin:12px 0}
  code{display:block;word-break:break-all;background:#1d2228;padding:12px;border-radius:8px;user-select:all}
  ul{padding-left:20px}
  a{color:#8ab4f8}
  p.note{color:#9aa0a6;font-size:14px}
  p.warn{color:#fdd663;font-size:14px}
</style>";

const NOTES: &str = "<p class=\"note\">On the phone: scan the code. On another computer: \
TermPocket › Welcome › PCs › Add a PC, then type the address of your relay (or this PC's \
Tailscale name) and this code.</p>
<p class=\"note\">TermPocket asks you on this PC before the device is added.</p>
<p class=\"note\">If you start TermPocket from the phone's home screen, open it there and type \
the code (a scanned link opens the browser, which keeps its own pairing).</p>";

const LEGACY_ON: &str = "<p class=\"note\">Phones paired earlier keep working (legacy pairing). \
Manage devices on the Welcome page › Devices.</p>";

const LEGACY_OFF: &str = "<p class=\"note\">Legacy pairing is turned off: phones paired with the \
old link must pair again with a code. Manage devices on the Welcome page › Devices.</p>";

/// pairing.js `renderPage(session, {legacyEnabled})`; `session` is `pair.begin`'s result (or
/// `null`).
pub(crate) fn render(session: &Value, env: &PageEnv) -> String {
    let link = session
        .get("link")
        .and_then(Value::as_str)
        .filter(|l| !l.is_empty());
    let svg = link.map(qr_svg).unwrap_or_default();
    let mut route_lines = String::new();
    if let Some(list) = session.get("routes").and_then(Value::as_array) {
        for r in list {
            let kind = r.get("kind").and_then(Value::as_str).unwrap_or_default();
            let url = r.get("url").and_then(Value::as_str).unwrap_or_default();
            let label = escape_html(route_label(kind));
            route_lines.push_str(&format!("<li>{label}: {}</li>", escape_html(url)));
        }
    }
    let lan: Vec<&String> = env.lan_urls.iter().filter(|u| !u.is_empty()).collect();
    let reach = if link.is_some() {
        String::new()
    } else {
        let lan_note = if lan.is_empty() {
            String::new()
        } else {
            let list: Vec<String> = lan.iter().map(|u| escape_html(u)).collect();
            format!("; computers on this network can use {}", list.join(" or "))
        };
        format!(
            "<p class=\"warn\">Set up Tailscale or your relay so phones can reach this \
             PC{lan_note}.</p>"
        )
    };
    let old_note = if env.relay_old {
        "<p class=\"warn\">Update your relay (docs/relay.md) to pair phones through it.</p>"
    } else {
        ""
    };
    let legacy_note = if env.legacy_enabled {
        LEGACY_ON
    } else {
        LEGACY_OFF
    };
    let code = session
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let expires = session
        .get("expiresAt")
        .and_then(Value::as_u64)
        .unwrap_or(env.now);
    let qr = if svg.is_empty() {
        String::new()
    } else {
        format!("<div class=\"qr\">{svg}</div>")
    };
    let link_block = link
        .map(|l| format!("<code>{}</code>", escape_html(l)))
        .unwrap_or_default();
    let routes = if route_lines.is_empty() {
        String::new()
    } else {
        format!("<ul>{route_lines}</ul>")
    };
    let mut out = String::new();
    out.push_str("<!doctype html>\n");
    out.push_str("<html lang=\"en\"><head><meta charset=\"utf-8\">");
    out.push_str("<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n");
    out.push_str("<meta name=\"referrer\" content=\"no-referrer\">\n");
    out.push_str("<title>Pair a device</title>\n");
    out.push_str(STYLE);
    out.push_str("</head>\n<body><main>\n<h1>Pair a device</h1>\n");
    out.push_str(&format!(
        "<div class=\"code\">{}</div>\n",
        escape_html(code)
    ));
    let until = escape_html(&local_hhmm(expires));
    out.push_str(&format!(
        "<p>Valid until {until}. Each code works once.</p>\n"
    ));
    out.push_str(&format!(
        "{qr}\n{link_block}\n{reach}{old_note}\n{routes}\n"
    ));
    out.push_str("<p><a href=\"/pair?new=1\">New code</a></p>\n");
    out.push_str(NOTES);
    out.push('\n');
    out.push_str(legacy_note);
    out.push_str("\n</main></body></html>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn env() -> PageEnv {
        PageEnv {
            legacy_enabled: true,
            lan_urls: Vec::new(),
            relay_old: false,
            now: 0,
        }
    }

    #[test]
    fn escaping_and_qr() {
        let want = "&lt;a href=&quot;x&quot;&gt;&#39;&amp;&#39;&lt;/a&gt;";
        assert_eq!(escape_html("<a href=\"x\">'&'</a>"), want);
        let svg = qr_svg("https://pc.example.com/?m=ABCDEFGH#pair=0123456789");
        assert!(svg.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 "));
        assert!(svg.contains("width=\"280\" height=\"280\""));
        assert!(svg.contains("h1v1h-1z"));
        assert!(svg.contains("fill=\"#fff\"/><path d=\"M"));
        // 4 modules of quiet zone on each side of a symbol of at least 21 modules.
        let size: usize = svg
            .split("viewBox=\"0 0 ")
            .nth(1)
            .and_then(|s| s.split(' ').next())
            .and_then(|s| s.parse().ok())
            .unwrap();
        assert!((29..=185).contains(&size), "{size}");
    }

    #[test]
    fn a_page_with_a_link() {
        let session = json!({
            "pairId": "pp_x", "code": "ABCDE-FGHJK", "expiresAt": 1_000_000u64,
            "machineId": "M1234567", "name": "PC",
            "routes": [{"kind": "relay", "url": "https://pc.example.com"},
                       {"kind": "manual", "url": "https://a.example.com/<x>"}],
            "link": "https://pc.example.com/?m=M1234567#pair=ABCDEFGHJK",
        });
        let page = render(&session, &env());
        assert!(page.starts_with("<!doctype html>\n<html lang=\"en\"><head>"));
        assert!(page.contains("<div class=\"code\">ABCDE-FGHJK</div>"));
        assert!(page.contains("<div class=\"qr\"><svg"));
        let link = "<code>https://pc.example.com/?m=M1234567#pair=ABCDEFGHJK</code>";
        assert!(page.contains(link));
        let routes = "<ul><li>Relay: https://pc.example.com</li>\
                      <li>Address: https://a.example.com/&lt;x&gt;</li></ul>";
        assert!(page.contains(routes), "{page}");
        assert!(page.contains("<p><a href=\"/pair?new=1\">New code</a></p>"));
        assert!(page.contains("Phones paired earlier keep working (legacy pairing)."));
        assert!(!page.contains("class=\"warn\""));
        assert!(page.ends_with("</main></body></html>"));
    }

    #[test]
    fn a_page_without_a_link() {
        let session = json!({"code": "ABCDE-FGHJK", "expiresAt": 0, "routes": [], "link": null});
        let page = render(
            &session,
            &PageEnv {
                legacy_enabled: false,
                lan_urls: vec!["http://192.168.1.2:8765".to_string()],
                relay_old: true,
                now: 0,
            },
        );
        let want = "<p class=\"warn\">Set up Tailscale or your relay so phones can reach this PC; \
                    computers on this network can use http://192.168.1.2:8765.</p>\
                    <p class=\"warn\">Update your relay (docs/relay.md) to pair phones through it.</p>";
        assert!(page.contains(want), "{page}");
        assert!(!page.contains("<svg"));
        assert!(!page.contains("<ul>"));
        assert!(page.contains("Legacy pairing is turned off"));
        assert!(page.contains("<p>Valid until "));
    }
}
