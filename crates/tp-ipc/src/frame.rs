//! JSON-line framing of the terminal-host pipe (PROTOCOL.md §7.1).
//!
//! Each message is `JSON.stringify(obj) + "\n"`. Readers tolerate a trailing `\r`; lines that are
//! blank after trimming are skipped by the callers. A line longer than the cap (4096 bytes before
//! authentication, 8 MiB after) ends the connection.

use std::borrow::Cow;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};

/// Longest line accepted before authentication.
pub const PREAUTH_CAP: usize = 4096;
/// Longest line accepted after authentication.
pub const LINE_CAP: usize = 8 * 1024 * 1024;

/// Why a line could not be read.
#[derive(Debug, PartialEq, Eq)]
pub enum ReadErr {
    /// The line is longer than the cap (the connection must be closed).
    TooLong,
    Io(String),
}

impl std::fmt::Display for ReadErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadErr::TooLong => write!(f, "line too long"),
            ReadErr::Io(e) => write!(f, "{e}"),
        }
    }
}

/// Reads one line of at most `cap` bytes, without the `\n` and a trailing `\r`. `Ok(None)` at
/// EOF. Invalid UTF-8 becomes U+FFFD (as Node's `setEncoding('utf8')`). A last line without a
/// newline at EOF is returned as a line.
pub async fn read_line<R: AsyncRead + Unpin>(
    r: &mut BufReader<R>,
    cap: usize,
) -> Result<Option<String>, ReadErr> {
    let mut buf = Vec::new();
    let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
    let read = (&mut *r).take(limit).read_until(b'\n', &mut buf).await;
    let n = match read {
        Ok(n) => n,
        Err(e) => return Err(ReadErr::Io(e.to_string())),
    };
    if n == 0 {
        return Ok(None);
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
    } else if buf.len() > cap {
        return Err(ReadErr::TooLong);
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    if buf.len() > cap {
        return Err(ReadErr::TooLong);
    }
    let line = match String::from_utf8(buf) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    };
    Ok(Some(line))
}

/// Replaces every `\uD800`–`\uDFFF` escape that is not part of a valid surrogate pair with
/// `\ufffd`, so serde accepts what Node's `JSON.parse` accepts. Escaped backslashes (`\\u…`)
/// are not escapes and stay untouched.
pub fn scrub_lone_surrogates(line: &str) -> Cow<'_, str> {
    if !line.contains("\\u") {
        return Cow::Borrowed(line);
    }
    let bytes = line.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes.get(i) != Some(&b'\\') {
            i += 1;
            continue;
        }
        if bytes.get(i + 1) != Some(&b'u') {
            // Any other escape: skip the backslash and the escaped character.
            i += 2;
            continue;
        }
        let Some(unit) = hex4(bytes, i + 2) else {
            i += 2;
            continue;
        };
        if (0xD800..0xDC00).contains(&unit) {
            let low = if bytes.get(i + 6) == Some(&b'\\') && bytes.get(i + 7) == Some(&b'u') {
                hex4(bytes, i + 8)
            } else {
                None
            };
            if matches!(low, Some(l) if (0xDC00..0xE000).contains(&l)) {
                i += 12;
                continue;
            }
        } else if !(0xDC00..0xE000).contains(&unit) {
            i += 6;
            continue;
        }
        // A lone surrogate at i..i+6.
        let s = out.get_or_insert_with(|| String::with_capacity(line.len()));
        s.push_str(line.get(copied..i).unwrap_or_default());
        s.push_str("\\ufffd");
        i += 6;
        copied = i;
    }
    match out {
        Some(mut s) => {
            s.push_str(line.get(copied..).unwrap_or_default());
            Cow::Owned(s)
        }
        None => Cow::Borrowed(line),
    }
}

fn hex4(bytes: &[u8], at: usize) -> Option<u32> {
    let digits = bytes.get(at..at + 4)?;
    let mut value = 0u32;
    for d in digits {
        let v = char::from(*d).to_digit(16)?;
        value = value * 16 + v;
    }
    Some(value)
}

/// Compact JSON plus `"\n"`.
pub fn to_line(v: &serde_json::Value) -> String {
    let mut s = serde_json::to_string(v).unwrap_or_default();
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_all(input: &[u8], cap: usize) -> Vec<Result<Option<String>, ReadErr>> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut r = BufReader::new(input);
            let mut out = Vec::new();
            loop {
                let got = read_line(&mut r, cap).await;
                let stop = !matches!(got, Ok(Some(_)));
                out.push(got);
                if stop {
                    return out;
                }
            }
        })
    }

    #[test]
    fn lines_and_carriage_returns() {
        let got = read_all(b"{\"a\":1}\r\n\n  \n{\"b\":2}", PREAUTH_CAP);
        assert_eq!(got[0], Ok(Some("{\"a\":1}".to_string())));
        assert_eq!(got[1], Ok(Some(String::new())));
        assert_eq!(got[2], Ok(Some("  ".to_string())));
        assert_eq!(got[3], Ok(Some("{\"b\":2}".to_string())));
        assert_eq!(got[4], Ok(None));
    }

    #[test]
    fn caps() {
        let mut long = vec![b'x'; PREAUTH_CAP];
        long.push(b'\n');
        let got = read_all(&long, PREAUTH_CAP);
        assert_eq!(
            got[0].as_ref().unwrap().as_ref().unwrap().len(),
            PREAUTH_CAP
        );
        let too_long = vec![b'x'; 64 * 1024];
        assert_eq!(read_all(&too_long, PREAUTH_CAP)[0], Err(ReadErr::TooLong));
        let mut big = vec![b'y'; LINE_CAP];
        big.push(b'\n');
        let got = read_all(&big, LINE_CAP);
        assert_eq!(got[0].as_ref().unwrap().as_ref().unwrap().len(), LINE_CAP);
        let bigger = vec![b'y'; LINE_CAP + 2];
        assert_eq!(read_all(&bigger, LINE_CAP)[0], Err(ReadErr::TooLong));
    }

    #[test]
    fn lone_surrogates_are_scrubbed() {
        assert_eq!(
            scrub_lone_surrogates(r#"{"d":"\ud83d"}"#),
            r#"{"d":"\ufffd"}"#
        );
        assert_eq!(
            scrub_lone_surrogates(r#"{"d":"\udc00x"}"#),
            r#"{"d":"\ufffdx"}"#
        );
        let pair = r#"{"d":"\ud83d\ude00"}"#;
        assert!(matches!(scrub_lone_surrogates(pair), Cow::Borrowed(_)));
        let escaped = r#"{"d":"\\ud83d"}"#;
        assert_eq!(scrub_lone_surrogates(escaped), escaped);
        let mixed = r#"["\ud83d\ude00","\ud83d","\u0041"]"#;
        assert_eq!(
            scrub_lone_surrogates(mixed),
            r#"["\ud83d\ude00","\ufffd","\u0041"]"#
        );
        let v: serde_json::Value = serde_json::from_str(&scrub_lone_surrogates(mixed)).unwrap();
        assert_eq!(v[1], "\u{fffd}");
        assert_eq!(v[0], "\u{1f600}");
    }

    #[test]
    fn to_line_is_compact() {
        let v = serde_json::json!({"t": "res"});
        assert_eq!(to_line(&v), "{\"t\":\"res\"}\n");
    }
}
