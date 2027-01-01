//! Reading call parameters (`p`), with the VS Code extension's `requireString` rules.

use serde_json::Value;

use crate::error::SvcError;
use crate::util::is_lower_hex;

/// fs.blob and git.blob: the bytes of one call when `length` is not given, and at most.
const BLOB_LENGTH: u64 = 256 * 1024;
const BLOB_LENGTH_MAX: u64 = 1024 * 1024;

/// A non-empty string.
pub fn req_str<'a>(p: &'a Value, key: &str) -> Result<&'a str, SvcError> {
    match p.get(key).and_then(Value::as_str) {
        Some(s) if !s.is_empty() => Ok(s),
        _ => Err(SvcError::bad_param(key)),
    }
}

/// Absent or null is `None`; any other non-string is E_BADPARAM.
pub fn opt_str<'a>(p: &'a Value, key: &str) -> Result<Option<&'a str>, SvcError> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(SvcError::bad_param(key)),
    }
}

/// A boolean, else `default`.
pub fn opt_bool(p: &Value, key: &str, default: bool) -> bool {
    p.get(key).and_then(Value::as_bool).unwrap_or(default)
}

/// An integer clamped to `min..=max`: a float is truncated; anything else is `default`.
pub fn clamp_int(p: &Value, key: &str, min: i64, max: i64, default: i64) -> i64 {
    if min > max {
        return default;
    }
    let Some(v) = p.get(key) else {
        return default;
    };
    if let Some(n) = v.as_i64() {
        return n.clamp(min, max);
    }
    let Some(f) = v.as_f64() else {
        return default;
    };
    if !f.is_finite() {
        return default;
    }
    let f = f.trunc();
    if f <= min as f64 {
        return min;
    }
    if f >= max as f64 {
        return max;
    }
    f as i64
}

/// The part of a file that fs.blob and git.blob read: `offset` (default 0) and `length`
/// (1 byte to 1 MiB, default 256 KiB).
pub fn blob_range(p: &Value) -> Result<(u64, u64), SvcError> {
    let offset = opt_u64(p, "offset", 0)?;
    let length = opt_u64(p, "length", BLOB_LENGTH)?;
    if length == 0 || length > BLOB_LENGTH_MAX {
        return Err(SvcError::bad_param("length"));
    }
    Ok((offset, length))
}

/// A whole number, not negative. Absent or null is `default`; anything else is E_BADPARAM.
fn opt_u64(p: &Value, key: &str, default: u64) -> Result<u64, SvcError> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v.as_u64().ok_or_else(|| SvcError::bad_param(key)),
    }
}

/// 1..=max non-empty strings.
pub fn req_str_array(p: &Value, key: &str, max: usize) -> Result<Vec<String>, SvcError> {
    let Some(items) = p.get(key).and_then(Value::as_array) else {
        return Err(SvcError::bad_param(key));
    };
    if items.is_empty() || items.len() > max {
        return Err(SvcError::bad_param(key));
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item.as_str() {
            Some(s) if !s.is_empty() => out.push(s.to_string()),
            _ => return Err(SvcError::bad_param(key)),
        }
    }
    Ok(out)
}

/// A string that may be empty (file content).
pub fn content_str<'a>(p: &'a Value, key: &str) -> Result<&'a str, SvcError> {
    match p.get(key).and_then(Value::as_str) {
        Some(s) => Ok(s),
        None => Err(SvcError::bad_param(key)),
    }
}

/// `baseHash`: absent, `null`, or 64 lowercase hex characters.
pub enum HashParam {
    Absent,
    Null,
    Hash(String),
}

/// Reads a [`HashParam`]; anything but the three forms is E_BADPARAM.
pub fn hash_param(p: &Value, key: &str) -> Result<HashParam, SvcError> {
    match p.get(key) {
        None => Ok(HashParam::Absent),
        Some(Value::Null) => Ok(HashParam::Null),
        Some(Value::String(s)) if is_hash(s) => Ok(HashParam::Hash(s.clone())),
        Some(_) => Err(SvcError::bad_param(key)),
    }
}

fn is_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(is_lower_hex)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn clamp_int_cases() {
        let p = json!({"nan": f64::NAN, "f": 7.9, "s": "12", "big": 1e300, "neg": -4, "ok": 30});
        assert_eq!(clamp_int(&p, "nan", 1, 50, 20), 20);
        assert_eq!(clamp_int(&p, "f", 1, 50, 20), 7);
        assert_eq!(clamp_int(&p, "s", 1, 50, 20), 20);
        assert_eq!(clamp_int(&p, "big", 1, 50, 20), 50);
        assert_eq!(clamp_int(&p, "neg", 1, 50, 20), 1);
        assert_eq!(clamp_int(&p, "ok", 1, 50, 20), 30);
        assert_eq!(clamp_int(&p, "missing", 1, 50, 20), 20);
    }

    #[test]
    fn blob_range_cases() {
        let default = blob_range(&json!({})).unwrap();
        assert_eq!(default, (0, 262_144));
        let p = json!({"offset": null, "length": null});
        assert_eq!(blob_range(&p).unwrap(), default);
        let p = json!({"offset": 7, "length": 1_048_576});
        assert_eq!(blob_range(&p).unwrap(), (7, 1_048_576));
        for length in [json!(0), json!(-1), json!(1_048_577), json!("5")] {
            let e = blob_range(&json!({"length": length})).unwrap_err();
            assert_eq!(e.code, "E_BADPARAM");
            assert_eq!(e.message, "missing or invalid parameter: length");
        }
        for offset in [json!(-1), json!(1.5), json!("0")] {
            let e = blob_range(&json!({"offset": offset})).unwrap_err();
            assert_eq!(e.message, "missing or invalid parameter: offset");
        }
    }

    #[test]
    fn req_str_array_cases() {
        let many: Vec<String> = (0..1001).map(|i| format!("f{i}")).collect();
        let p = json!({"empty": [], "many": many, "mixed": ["a", 1], "blank": [""], "ok": ["a"]});
        assert!(req_str_array(&p, "empty", 1000).is_err());
        assert!(req_str_array(&p, "many", 1000).is_err());
        assert!(req_str_array(&p, "mixed", 1000).is_err());
        assert!(req_str_array(&p, "blank", 1000).is_err());
        assert!(req_str_array(&p, "missing", 1000).is_err());
        assert_eq!(req_str_array(&p, "ok", 1000).unwrap(), vec!["a"]);
    }

    #[test]
    fn hash_param_cases() {
        let good = "a".repeat(64);
        let p = json!({"null": null, "good": good, "short": "abc", "upper": "A".repeat(64)});
        assert!(matches!(hash_param(&p, "absent"), Ok(HashParam::Absent)));
        assert!(matches!(hash_param(&p, "null"), Ok(HashParam::Null)));
        assert!(matches!(hash_param(&p, "good"), Ok(HashParam::Hash(h)) if h == good));
        assert!(hash_param(&p, "short").is_err());
        assert!(hash_param(&p, "upper").is_err());
    }

    #[test]
    fn strings() {
        let p = json!({"a": "x", "e": "", "n": null, "num": 3});
        assert_eq!(req_str(&p, "a").unwrap(), "x");
        assert!(req_str(&p, "e").is_err());
        assert_eq!(opt_str(&p, "n").unwrap(), None);
        assert!(opt_str(&p, "num").is_err());
        assert_eq!(content_str(&p, "e").unwrap(), "");
        assert!(opt_bool(&json!({"b": true}), "b", false));
    }
}
