//! Parameter helpers of the helper-backed methods (m67 §5.2; winhelper.js:100-131), the
//! JavaScript number rules they follow, and the ordered JSON the `[dryrun]` lines print.

use serde_json::{Number, Value};

use crate::door::DoorError;
use crate::jsonfile::{self, OValue};

/// An error without a code (`{e}` on the wire), as Node's `new Error(text)`.
pub(crate) fn plain(message: impl Into<String>) -> DoorError {
    DoorError {
        code: None,
        message: message.into(),
        data: None,
    }
}

/// `invalid params: <msg>`.
pub(crate) fn invalid(msg: &str) -> DoorError {
    plain(format!("invalid params: {msg}"))
}

/// The `p` of a call as Node's `paramsObject`: anything but an object reads as `{}`
/// (`Value::get` on a non-object finds nothing, so callers simply read through it).
pub(crate) fn params_object(p: Value) -> Value {
    if p.is_object() {
        p
    } else {
        Value::Object(serde_json::Map::new())
    }
}

/// `undefined` or `null`.
pub(crate) fn absent(v: Option<&Value>) -> bool {
    matches!(v, None | Some(Value::Null))
}

/// `Math.min(hi, Math.max(lo, n))`.
pub(crate) fn clamp(n: f64, lo: f64, hi: f64) -> f64 {
    hi.min(lo.max(n))
}

/// `Math.round`: halves go up (towards +∞).
pub(crate) fn js_round(v: f64) -> f64 {
    let r = v.round();
    if v - r == 0.5 {
        r + 1.0
    } else {
        r
    }
}

/// A value that `Number.isInteger` accepts.
pub(crate) fn js_integer(v: Option<&Value>) -> Option<f64> {
    let f = v?.as_f64()?;
    (f.is_finite() && f.fract() == 0.0).then_some(f)
}

/// `Number(v)` of a JSON value (NaN where JavaScript gives NaN).
pub(crate) fn js_to_number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => {
            let t = crate::util::js_trim(s);
            if t.is_empty() {
                return 0.0;
            }
            t.parse::<f64>().unwrap_or(f64::NAN)
        }
        Some(Value::Array(items)) => match items.as_slice() {
            [] => 0.0,
            [one] if !one.is_array() && !one.is_object() => js_to_number(Some(one)),
            _ => f64::NAN,
        },
        Some(Value::Object(_)) => f64::NAN,
    }
}

/// `Number(v) || 0`.
pub(crate) fn number_or_zero(v: Option<&Value>) -> f64 {
    let n = js_to_number(v);
    if n.is_nan() {
        0.0
    } else {
        n
    }
}

/// JavaScript truthiness of a JSON value (`undefined` is falsy).
pub(crate) fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// A number as JSON: integers (within 2^53) without a fraction, as JavaScript writes them.
pub(crate) fn num(f: f64) -> Value {
    Value::Number(number(f))
}

fn number(f: f64) -> Number {
    const SAFE: f64 = 9_007_199_254_740_992.0;
    if f.fract() == 0.0 && f.abs() <= SAFE {
        // Exact: an integral value within ±2^53.
        return Number::from(f as i64);
    }
    Number::from_f64(f).unwrap_or_else(|| Number::from(0))
}

/// `optNumber`: absent → `def`; not a number → `<key> must be a number`; else clamped.
pub(crate) fn opt_number(
    p: &Value,
    key: &str,
    def: f64,
    lo: f64,
    hi: f64,
) -> Result<f64, DoorError> {
    let v = p.get(key);
    if absent(v) {
        return Ok(def);
    }
    match v.and_then(Value::as_f64) {
        Some(n) if n.is_finite() => Ok(clamp(n, lo, hi)),
        _ => Err(invalid(&format!("{key} must be a number"))),
    }
}

/// `optInteger`: `<key> must be an integer`, `<key> must be between <lo> and <hi>`.
pub(crate) fn opt_integer(
    p: &Value,
    key: &str,
    def: i64,
    lo: i64,
    hi: i64,
) -> Result<i64, DoorError> {
    let v = p.get(key);
    if absent(v) {
        return Ok(def);
    }
    let Some(n) = js_integer(v) else {
        return Err(invalid(&format!("{key} must be an integer")));
    };
    // Exact for the small bounds used here.
    let (flo, fhi) = (lo as f64, hi as f64);
    if n < flo || n > fhi {
        return Err(invalid(&format!("{key} must be between {lo} and {hi}")));
    }
    // Between two i64 bounds: exact.
    Ok(n as i64)
}

/// `optEnum`: `<key> is required (<a|b>)` without a default, `<key> must be one of <a|b>`.
pub(crate) fn opt_enum(
    p: &Value,
    key: &str,
    values: &[&'static str],
    def: Option<&'static str>,
) -> Result<&'static str, DoorError> {
    let v = p.get(key);
    let list = values.join("|");
    if absent(v) {
        return def.ok_or_else(|| invalid(&format!("{key} is required ({list})")));
    }
    let text = v.and_then(Value::as_str);
    let found = text.and_then(|s| values.iter().copied().find(|x| *x == s));
    match found {
        Some(x) => Ok(x),
        None => Err(invalid(&format!("{key} must be one of {list}"))),
    }
}

// ---- ordered JSON (the `[dryrun]` lines print `JSON.stringify` of objects built in order) ----

/// An object with its keys in this order.
pub(crate) fn obj(fields: Vec<(&str, OValue)>) -> OValue {
    let pairs = fields.into_iter().map(|(k, v)| (k.to_string(), v));
    OValue::Obj(pairs.collect())
}

pub(crate) fn onum(f: f64) -> OValue {
    OValue::Num(number(f))
}

pub(crate) fn ostr(s: &str) -> OValue {
    OValue::Str(s.to_string())
}

/// `JSON.stringify(v)` (compact).
pub(crate) fn compact(v: &OValue) -> String {
    let mut out = String::new();
    write_compact(&mut out, v);
    out
}

fn write_compact(out: &mut String, v: &OValue) {
    match v {
        OValue::Null => out.push_str("null"),
        OValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        OValue::Num(n) => out.push_str(&jsonfile::number_text(n)),
        OValue::Str(s) => out.push_str(&Value::String(s.clone()).to_string()),
        OValue::Arr(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_compact(out, item);
            }
            out.push(']');
        }
        OValue::Obj(fields) => {
            out.push('{');
            for (i, (k, item)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(k.clone()).to_string());
                out.push(':');
                write_compact(out, item);
            }
            out.push('}');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn msg(r: Result<impl std::fmt::Debug, DoorError>) -> String {
        r.unwrap_err().message
    }

    #[test]
    fn numbers_integers_and_enums() {
        let p = json!({"fps": 99, "q": "x", "n": null, "i": 2.0, "f": 2.5, "big": 70});
        assert_eq!(opt_number(&p, "fps", 2.0, 0.2, 15.0).unwrap(), 15.0);
        assert_eq!(opt_number(&p, "n", 2.0, 0.2, 15.0).unwrap(), 2.0);
        assert_eq!(opt_number(&p, "nope", 3.0, 0.2, 15.0).unwrap(), 3.0);
        let e = msg(opt_number(&p, "q", 2.0, 0.0, 1.0));
        assert_eq!(e, "invalid params: q must be a number");
        assert_eq!(opt_integer(&p, "i", 0, -1, 64).unwrap(), 2);
        let e = msg(opt_integer(&p, "f", 0, -1, 64));
        assert_eq!(e, "invalid params: f must be an integer");
        assert_eq!(
            msg(opt_integer(&p, "big", 0, -1, 64)),
            "invalid params: big must be between -1 and 64"
        );
        let actions = ["move", "click"];
        assert_eq!(
            msg(opt_enum(&p, "action", &actions, None)),
            "invalid params: action is required (move|click)"
        );
        assert_eq!(
            msg(opt_enum(&p, "q", &actions, None)),
            "invalid params: q must be one of move|click"
        );
        let action = opt_enum(&p, "nope", &actions, Some("move")).unwrap();
        assert_eq!(action, "move");
        assert_eq!(params_object(json!([1])), json!({}));
        assert_eq!(params_object(json!("x")), json!({}));
    }

    #[test]
    fn javascript_number_rules() {
        assert_eq!(js_round(2.5), 3.0);
        assert_eq!(js_round(-2.5), -2.0);
        assert_eq!(js_round(0.49999999999999994), 0.0);
        assert_eq!(js_to_number(Some(&json!(" 12 "))), 12.0);
        assert_eq!(js_to_number(Some(&json!(""))), 0.0);
        assert_eq!(js_to_number(Some(&json!(null))), 0.0);
        assert_eq!(js_to_number(Some(&json!(true))), 1.0);
        assert_eq!(js_to_number(Some(&json!([7]))), 7.0);
        assert!(js_to_number(Some(&json!("abc"))).is_nan());
        assert!(js_to_number(None).is_nan());
        assert_eq!(number_or_zero(Some(&json!({}))), 0.0);
        assert!(truthy(Some(&json!(1))));
        assert!(!truthy(Some(&json!(0))));
        assert!(!truthy(Some(&json!(""))));
        assert!(!truthy(None));
        assert_eq!(num(3.0), json!(3));
        assert_eq!(num(0.5), json!(0.5));
        assert_eq!(js_integer(Some(&json!(5.0))), Some(5.0));
        assert_eq!(js_integer(Some(&json!(5.5))), None);
    }

    #[test]
    fn ordered_compact_json() {
        let v = obj(vec![
            ("vk", onum(65.0)),
            ("mods", OValue::Arr(vec![onum(17.0)])),
            ("char", ostr("\"é\u{1}")),
            ("x", onum(0.25)),
            ("ok", OValue::Bool(true)),
            ("none", OValue::Null),
        ]);
        let want = r#"{"vk":65,"mods":[17],"char":"\"é\u0001","x":0.25,"ok":true,"none":null}"#;
        assert_eq!(compact(&v), want);
    }
}
