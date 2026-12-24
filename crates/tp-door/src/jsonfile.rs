//! Order-preserving JSON for the engine's files (m67 §3.5, D12): read (a UTF-8 BOM stripped, key
//! order kept, a repeated key keeps its first place and its last value, as `JSON.parse`), write in
//! `JSON.stringify(v, null, 2) + "\n"` form, and replace a file atomically the way config.js does
//! (`<file>.<pid>.tmp`, 0600 on unix, rename retried on a locked target).

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Number, Value};

/// A JSON value whose objects keep their key order.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum OValue {
    Null,
    Bool(bool),
    Num(Number),
    Str(String),
    Arr(Vec<OValue>),
    Obj(Vec<(String, OValue)>),
}

impl OValue {
    /// The value of `key` when this is an object.
    pub(crate) fn get(&self, key: &str) -> Option<&OValue> {
        match self {
            OValue::Obj(fields) => fields.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            OValue::Str(s) => Some(s),
            _ => None,
        }
    }

    /// JavaScript's `String(v)` (`?? ''` already applied by the caller for null).
    pub(crate) fn js_string(&self) -> String {
        match self {
            OValue::Null => "null".to_string(),
            OValue::Bool(b) => b.to_string(),
            OValue::Num(n) => number_text(n),
            OValue::Str(s) => s.clone(),
            OValue::Arr(items) => {
                let parts: Vec<String> = items
                    .iter()
                    .map(|v| match v {
                        OValue::Null => String::new(),
                        other => other.js_string(),
                    })
                    .collect();
                parts.join(",")
            }
            OValue::Obj(_) => "[object Object]".to_string(),
        }
    }
}

impl<'de> Deserialize<'de> for OValue {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<OValue, D::Error> {
        d.deserialize_any(OVisitor)
    }
}

struct OVisitor;

impl<'de> Visitor<'de> for OVisitor {
    type Value = OValue;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<OValue, E> {
        Ok(OValue::Bool(v))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<OValue, E> {
        Ok(OValue::Num(Number::from(v)))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<OValue, E> {
        Ok(OValue::Num(Number::from(v)))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<OValue, E> {
        match Number::from_f64(v) {
            Some(n) => Ok(OValue::Num(n)),
            None => Ok(OValue::Null),
        }
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<OValue, E> {
        Ok(OValue::Str(v.to_string()))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<OValue, E> {
        Ok(OValue::Str(v))
    }

    fn visit_unit<E: de::Error>(self) -> Result<OValue, E> {
        Ok(OValue::Null)
    }

    fn visit_none<E: de::Error>(self) -> Result<OValue, E> {
        Ok(OValue::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<OValue, A::Error> {
        let mut items = Vec::new();
        while let Some(v) = seq.next_element::<OValue>()? {
            items.push(v);
        }
        Ok(OValue::Arr(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<OValue, A::Error> {
        let mut fields: Vec<(String, OValue)> = Vec::new();
        while let Some((k, v)) = map.next_entry::<String, OValue>()? {
            match fields.iter_mut().find(|(known, _)| *known == k) {
                Some(slot) => slot.1 = v,
                None => fields.push((k, v)),
            }
        }
        Ok(OValue::Obj(fields))
    }
}

/// Parses JSON text (a leading BOM is ignored).
pub(crate) fn parse(text: &str) -> Result<OValue, String> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    serde_json::from_str::<OValue>(text).map_err(|e| e.to_string())
}

/// The file's JSON; `Ok(None)` when it does not exist.
pub(crate) fn read(path: &Path) -> Result<Option<OValue>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    parse(&text).map(Some)
}

/// `JSON.stringify(v, null, 2) + "\n"`: the text config.js writes.
pub(crate) fn to_text(v: &OValue) -> String {
    let mut out = String::new();
    write_value(&mut out, v, 0);
    out.push('\n');
    out
}

/// A `serde_json::Value` as an `OValue` (objects in serde_json's key order).
#[cfg_attr(not(test), allow(dead_code))] // M7 (config.rs, devices.rs)
pub(crate) fn from_value(v: &Value) -> OValue {
    match v {
        Value::Null => OValue::Null,
        Value::Bool(b) => OValue::Bool(*b),
        Value::Number(n) => OValue::Num(n.clone()),
        Value::String(s) => OValue::Str(s.clone()),
        Value::Array(items) => OValue::Arr(items.iter().map(from_value).collect()),
        Value::Object(map) => OValue::Obj(
            map.iter()
                .map(|(k, v)| (k.clone(), from_value(v)))
                .collect(),
        ),
    }
}

/// An `OValue` as a `serde_json::Value` (key order is lost).
#[cfg_attr(not(test), allow(dead_code))] // M7 (config.rs)
pub(crate) fn to_value(v: &OValue) -> Value {
    match v {
        OValue::Null => Value::Null,
        OValue::Bool(b) => Value::Bool(*b),
        OValue::Num(n) => Value::Number(n.clone()),
        OValue::Str(s) => Value::String(s.clone()),
        OValue::Arr(items) => Value::Array(items.iter().map(to_value).collect()),
        OValue::Obj(fields) => {
            let mut map = serde_json::Map::new();
            for (k, v) in fields {
                map.insert(k.clone(), to_value(v));
            }
            Value::Object(map)
        }
    }
}

fn write_value(out: &mut String, v: &OValue, depth: usize) {
    match v {
        OValue::Null => out.push_str("null"),
        OValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        OValue::Num(n) => out.push_str(&number_text(n)),
        OValue::Str(s) => write_string(out, s),
        OValue::Arr(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                newline(out, depth + 1);
                write_value(out, item, depth + 1);
            }
            newline(out, depth);
            out.push(']');
        }
        OValue::Obj(fields) => {
            if fields.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (i, (k, item)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                newline(out, depth + 1);
                write_string(out, k);
                out.push_str(": ");
                write_value(out, item, depth + 1);
            }
            newline(out, depth);
            out.push('}');
        }
    }
}

fn newline(out: &mut String, depth: usize) {
    out.push('\n');
    for _ in 0..depth {
        out.push_str("  ");
    }
}

/// `JSON.stringify` of a string: `\"`, `\\`, `\b \f \n \r \t`, other C0 controls as lowercase
/// `\u00xx`, everything else raw.
fn write_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// A number as JavaScript prints it (`String(n)`): integers without `.0`, `1e+21`, `1e-7`.
pub(crate) fn number_text(n: &Number) -> String {
    const SAFE: u64 = 1 << 53;
    if let Some(u) = n.as_u64() {
        if u <= SAFE {
            return u.to_string();
        }
    }
    if let Some(i) = n.as_i64() {
        if i.unsigned_abs() <= SAFE {
            return i.to_string();
        }
    }
    js_number(n.as_f64().unwrap_or(0.0))
}

/// `Number.prototype.toString()` of a finite double.
pub(crate) fn js_number(x: f64) -> String {
    if !x.is_finite() {
        return "null".to_string();
    }
    if x == 0.0 {
        return "0".to_string();
    }
    let sign = if x < 0.0 { "-" } else { "" };
    // Shortest round-trip digits and the decimal exponent: "d.ddde±x".
    let sci = format!("{:e}", x.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap_or((sci.as_str(), "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let exp: i64 = exp.parse().unwrap_or(0);
    let k = i64::try_from(digits.len()).unwrap_or(1);
    let n = exp + 1;
    let body = if k <= n && n <= 21 {
        let zeros = usize::try_from(n - k).unwrap_or(0);
        format!("{digits}{}", "0".repeat(zeros))
    } else if 0 < n && n <= 21 {
        let at = usize::try_from(n).unwrap_or(0);
        format!("{}.{}", &digits[..at], &digits[at..])
    } else if -6 < n && n <= 0 {
        let zeros = usize::try_from(-n).unwrap_or(0);
        format!("0.{}{digits}", "0".repeat(zeros))
    } else {
        let e = n - 1;
        let esign = if e < 0 { "-" } else { "+" };
        let head = &digits[..1];
        let tail = &digits[1..];
        if tail.is_empty() {
            format!("{head}e{esign}{}", e.abs())
        } else {
            format!("{head}.{tail}e{esign}{}", e.abs())
        }
    };
    format!("{sign}{body}")
}

/// The temporary file of an atomic write: `<file>.<pid>.tmp`.
pub(crate) fn tmp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!("{name}.{}.tmp", std::process::id()))
}

/// Writes `to_text(v)` to `<file>.<pid>.tmp` (0600 on unix) and renames it over the file; a rename
/// refused because the target is in use is retried 3 times, 100 ms apart. The tmp file is removed
/// on failure.
pub(crate) fn write_atomic(path: &Path, v: &OValue) -> Result<(), String> {
    write_text_atomic(path, &to_text(v))
}

pub(crate) fn write_text_atomic(path: &Path, text: &str) -> Result<(), String> {
    let tmp = tmp_path(path);
    if let Err(e) = write_tmp(&tmp, text) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot write {}: {e}", tmp.display()));
    }
    let mut attempt = 0;
    loop {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) if attempt < 3 && retryable(&e) => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("cannot replace {}: {e}", path.display()));
            }
        }
    }
}

fn write_tmp(tmp: &Path, text: &str) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(tmp)?;
    file.write_all(text.as_bytes())?;
    file.flush()
}

/// EPERM / EBUSY / EACCES (config.js): access denied (5) or a sharing violation (32) on Windows.
fn retryable(e: &std::io::Error) -> bool {
    let code = e.raw_os_error().unwrap_or(0);
    if cfg!(windows) {
        return code == 5 || code == 32;
    }
    code == 1 || code == 13 || code == 16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("tp-door-jsonfile-{name}-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn stringify_matches_node() {
        let text = concat!(
            "{\"b\":1,\"a\":[1,2.5,{\"x\":null,\"y\":[]},{}],",
            "\"s\":\"é\\u0001\\n\\\"\\\\\\t\\b\\f\\r\\u001f\u{2028}\",\"t\":true}"
        );
        let v = parse(text).unwrap();
        let want = concat!(
            "{\n  \"b\": 1,\n  \"a\": [\n    1,\n    2.5,\n    {\n      \"x\": null,\n",
            "      \"y\": []\n    },\n    {}\n  ],\n",
            "  \"s\": \"é\\u0001\\n\\\"\\\\\\t\\b\\f\\r\\u001f\u{2028}\",\n  \"t\": true\n}\n"
        );
        assert_eq!(to_text(&v), want);
        assert_eq!(to_text(&OValue::Arr(vec![])), "[]\n");
        assert_eq!(to_text(&OValue::Str("x".into())), "\"x\"\n");
    }

    #[test]
    fn numbers_print_as_javascript() {
        let cases = [
            ("1", "1"),
            ("-0", "0"),
            ("1.0", "1"),
            ("1.5", "1.5"),
            ("100", "100"),
            ("1e21", "1e+21"),
            ("1e20", "100000000000000000000"),
            ("123456789012345680000", "123456789012345680000"),
            ("0.000001", "0.000001"),
            ("0.0000001", "1e-7"),
            ("1.25e-7", "1.25e-7"),
            ("-2.5e+30", "-2.5e+30"),
            ("9007199254740993", "9007199254740992"),
            ("0.1", "0.1"),
            ("123.456", "123.456"),
        ];
        for (input, want) in cases {
            let v = parse(input).unwrap();
            assert_eq!(to_text(&v).trim_end(), want, "{input}");
        }
    }

    #[test]
    fn order_bom_and_repeated_keys() {
        let v = parse("\u{FEFF}{\"z\":1,\"a\":2,\"z\":3}").unwrap();
        assert_eq!(to_text(&v), "{\n  \"z\": 3,\n  \"a\": 2\n}\n");
        assert_eq!(v.get("z"), Some(&OValue::Num(Number::from(3))));
        assert!(parse("{").is_err());
        assert_eq!(
            OValue::Arr(vec![OValue::Null, OValue::Str("a".into())]).js_string(),
            ",a"
        );
        let back = to_value(&v);
        assert_eq!(back["a"], 2);
        assert_eq!(from_value(&back).get("z"), v.get("z"));
    }

    #[test]
    fn atomic_write_and_read() {
        let dir = temp("write");
        let file = dir.join("relay.json");
        assert_eq!(read(&file).unwrap(), None);
        let v = OValue::Obj(vec![(
            "url".into(),
            OValue::Str("wss://pc.example.com".into()),
        )]);
        write_atomic(&file, &v).unwrap();
        assert_eq!(read(&file).unwrap(), Some(v.clone()));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), to_text(&v));
        let tmp = tmp_path(&file);
        assert!(tmp
            .to_string_lossy()
            .ends_with(&format!("relay.json.{}.tmp", std::process::id())));
        assert!(!tmp.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // A target that cannot be replaced (a folder): the tmp file goes away.
        let blocked = dir.join("blocked");
        std::fs::create_dir_all(blocked.join("inner")).unwrap();
        assert!(write_atomic(&blocked, &v).is_err());
        assert!(!tmp_path(&blocked).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn a_locked_target_is_retried() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = temp("locked");
        let file = dir.join("config.json");
        std::fs::write(&file, "{}").unwrap();
        // Opened without FILE_SHARE_DELETE: rename over it fails until the handle closes.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1)
            .open(&file)
            .unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(held);
        });
        let v = OValue::Obj(vec![("a".into(), OValue::Bool(true))]);
        write_atomic(&file, &v).unwrap();
        release.join().unwrap();
        assert_eq!(read(&file).unwrap(), Some(v));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
