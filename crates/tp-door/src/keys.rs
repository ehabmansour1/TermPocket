//! The key tables of `input.keyraw` and `input.key` and the coordinate mapping of `input.mouse`
//! (m67 §5.6; screen.js:74-280). Checked against `agent/test/vectors/keys.json`.

use serde_json::{json, Value};

use crate::door::DoorError;
use crate::jsonfile::{self, OValue};
use crate::params::{clamp, invalid, num, obj, onum, ostr};
use crate::util::js_slice;

/// DOM `KeyboardEvent.code` → (virtual key, set-1 scan code, inject by virtual key). Scan codes
/// ≥ 0xE000 are E0-prefixed ("extended") keys; the vk-mode keys (Pause, NumLock, media and
/// volume keys) have no plain make code a layout maps reliably.
const KEY_CODE_TABLE: &[(&str, u16, u16, bool)] = &[
    ("KeyQ", 0x51, 0x10, false),
    ("KeyW", 0x57, 0x11, false),
    ("KeyE", 0x45, 0x12, false),
    ("KeyR", 0x52, 0x13, false),
    ("KeyT", 0x54, 0x14, false),
    ("KeyY", 0x59, 0x15, false),
    ("KeyU", 0x55, 0x16, false),
    ("KeyI", 0x49, 0x17, false),
    ("KeyO", 0x4f, 0x18, false),
    ("KeyP", 0x50, 0x19, false),
    ("KeyA", 0x41, 0x1e, false),
    ("KeyS", 0x53, 0x1f, false),
    ("KeyD", 0x44, 0x20, false),
    ("KeyF", 0x46, 0x21, false),
    ("KeyG", 0x47, 0x22, false),
    ("KeyH", 0x48, 0x23, false),
    ("KeyJ", 0x4a, 0x24, false),
    ("KeyK", 0x4b, 0x25, false),
    ("KeyL", 0x4c, 0x26, false),
    ("KeyZ", 0x5a, 0x2c, false),
    ("KeyX", 0x58, 0x2d, false),
    ("KeyC", 0x43, 0x2e, false),
    ("KeyV", 0x56, 0x2f, false),
    ("KeyB", 0x42, 0x30, false),
    ("KeyN", 0x4e, 0x31, false),
    ("KeyM", 0x4d, 0x32, false),
    ("Digit1", 0x31, 0x02, false),
    ("Digit2", 0x32, 0x03, false),
    ("Digit3", 0x33, 0x04, false),
    ("Digit4", 0x34, 0x05, false),
    ("Digit5", 0x35, 0x06, false),
    ("Digit6", 0x36, 0x07, false),
    ("Digit7", 0x37, 0x08, false),
    ("Digit8", 0x38, 0x09, false),
    ("Digit9", 0x39, 0x0a, false),
    ("Digit0", 0x30, 0x0b, false),
    ("F1", 0x70, 0x3b, false),
    ("F2", 0x71, 0x3c, false),
    ("F3", 0x72, 0x3d, false),
    ("F4", 0x73, 0x3e, false),
    ("F5", 0x74, 0x3f, false),
    ("F6", 0x75, 0x40, false),
    ("F7", 0x76, 0x41, false),
    ("F8", 0x77, 0x42, false),
    ("F9", 0x78, 0x43, false),
    ("F10", 0x79, 0x44, false),
    ("F11", 0x7a, 0x57, false),
    ("F12", 0x7b, 0x58, false),
    ("F13", 0x7c, 0x64, false),
    ("F14", 0x7d, 0x65, false),
    ("F15", 0x7e, 0x66, false),
    ("F16", 0x7f, 0x67, false),
    ("F17", 0x80, 0x68, false),
    ("F18", 0x81, 0x69, false),
    ("F19", 0x82, 0x6a, false),
    ("F20", 0x83, 0x6b, false),
    ("F21", 0x84, 0x6c, false),
    ("F22", 0x85, 0x6d, false),
    ("F23", 0x86, 0x6e, false),
    ("F24", 0x87, 0x76, false),
    ("Escape", 0x1b, 0x01, false),
    ("Minus", 0xbd, 0x0c, false),
    ("Equal", 0xbb, 0x0d, false),
    ("Backspace", 0x08, 0x0e, false),
    ("Tab", 0x09, 0x0f, false),
    ("BracketLeft", 0xdb, 0x1a, false),
    ("BracketRight", 0xdd, 0x1b, false),
    ("Enter", 0x0d, 0x1c, false),
    ("ControlLeft", 0xa2, 0x1d, false),
    ("Semicolon", 0xba, 0x27, false),
    ("Quote", 0xde, 0x28, false),
    ("Backquote", 0xc0, 0x29, false),
    ("ShiftLeft", 0xa0, 0x2a, false),
    ("Backslash", 0xdc, 0x2b, false),
    ("Comma", 0xbc, 0x33, false),
    ("Period", 0xbe, 0x34, false),
    ("Slash", 0xbf, 0x35, false),
    ("ShiftRight", 0xa1, 0x36, false),
    ("AltLeft", 0xa4, 0x38, false),
    ("Space", 0x20, 0x39, false),
    ("CapsLock", 0x14, 0x3a, false),
    ("IntlBackslash", 0xe2, 0x56, false),
    ("IntlRo", 0xc1, 0x73, false),
    ("IntlYen", 0xdc, 0x7d, false),
    ("ControlRight", 0xa3, 0xe01d, false),
    ("AltRight", 0xa5, 0xe038, false),
    ("MetaLeft", 0x5b, 0xe05b, false),
    ("MetaRight", 0x5c, 0xe05c, false),
    ("OSLeft", 0x5b, 0xe05b, false),
    ("OSRight", 0x5c, 0xe05c, false),
    ("ContextMenu", 0x5d, 0xe05d, false),
    ("Insert", 0x2d, 0xe052, false),
    ("Delete", 0x2e, 0xe053, false),
    ("Home", 0x24, 0xe047, false),
    ("End", 0x23, 0xe04f, false),
    ("PageUp", 0x21, 0xe049, false),
    ("PageDown", 0x22, 0xe051, false),
    ("ArrowUp", 0x26, 0xe048, false),
    ("ArrowDown", 0x28, 0xe050, false),
    ("ArrowLeft", 0x25, 0xe04b, false),
    ("ArrowRight", 0x27, 0xe04d, false),
    ("PrintScreen", 0x2c, 0xe037, false),
    ("ScrollLock", 0x91, 0x46, false),
    ("Pause", 0x13, 0x45, true),
    ("NumLock", 0x90, 0xe045, true),
    ("Numpad7", 0x67, 0x47, false),
    ("Numpad8", 0x68, 0x48, false),
    ("Numpad9", 0x69, 0x49, false),
    ("NumpadSubtract", 0x6d, 0x4a, false),
    ("Numpad4", 0x64, 0x4b, false),
    ("Numpad5", 0x65, 0x4c, false),
    ("Numpad6", 0x66, 0x4d, false),
    ("NumpadAdd", 0x6b, 0x4e, false),
    ("Numpad1", 0x61, 0x4f, false),
    ("Numpad2", 0x62, 0x50, false),
    ("Numpad3", 0x63, 0x51, false),
    ("Numpad0", 0x60, 0x52, false),
    ("NumpadDecimal", 0x6e, 0x53, false),
    ("NumpadMultiply", 0x6a, 0x37, false),
    ("NumpadDivide", 0x6f, 0xe035, false),
    ("NumpadEnter", 0x0d, 0xe01c, false),
    ("NumpadEqual", 0x92, 0x59, false),
    ("NumpadComma", 0x6c, 0x7e, false),
    ("AudioVolumeMute", 0xad, 0xe020, true),
    ("AudioVolumeDown", 0xae, 0xe02e, true),
    ("AudioVolumeUp", 0xaf, 0xe030, true),
    ("VolumeMute", 0xad, 0xe020, true),
    ("VolumeDown", 0xae, 0xe02e, true),
    ("VolumeUp", 0xaf, 0xe030, true),
    ("MediaTrackNext", 0xb0, 0xe019, true),
    ("MediaTrackPrevious", 0xb1, 0xe010, true),
    ("MediaStop", 0xb2, 0xe024, true),
    ("MediaPlayPause", 0xb3, 0xe022, true),
];

/// Virtual-key codes of the named keys of `input.key` (case-insensitive), with their aliases.
const NAMED_KEYS: &[(&str, u16)] = &[
    ("enter", 0x0d),
    ("return", 0x0d),
    ("escape", 0x1b),
    ("esc", 0x1b),
    ("tab", 0x09),
    ("backspace", 0x08),
    ("delete", 0x2e),
    ("del", 0x2e),
    ("up", 0x26),
    ("arrowup", 0x26),
    ("down", 0x28),
    ("arrowdown", 0x28),
    ("left", 0x25),
    ("arrowleft", 0x25),
    ("right", 0x27),
    ("arrowright", 0x27),
    ("home", 0x24),
    ("end", 0x23),
    ("pageup", 0x21),
    ("pgup", 0x21),
    ("pagedown", 0x22),
    ("pgdn", 0x22),
    ("space", 0x20),
    ("insert", 0x2d),
    ("ins", 0x2d),
    ("printscreen", 0x2c),
    ("prtsc", 0x2c),
    ("capslock", 0x14),
    ("numlock", 0x90),
    ("scrolllock", 0x91),
    ("pause", 0x13),
    ("contextmenu", 0x5d),
    ("apps", 0x5d),
    ("menu", 0x5d),
    ("volumemute", 0xad),
    ("volumedown", 0xae),
    ("volumeup", 0xaf),
    ("medianext", 0xb0),
    ("mediaprev", 0xb1),
    ("mediaprevious", 0xb1),
    ("mediastop", 0xb2),
    ("mediaplaypause", 0xb3),
    ("f1", 0x70),
    ("f2", 0x71),
    ("f3", 0x72),
    ("f4", 0x73),
    ("f5", 0x74),
    ("f6", 0x75),
    ("f7", 0x76),
    ("f8", 0x77),
    ("f9", 0x78),
    ("f10", 0x79),
    ("f11", 0x7a),
    ("f12", 0x7b),
    ("f13", 0x7c),
    ("f14", 0x7d),
    ("f15", 0x7e),
    ("f16", 0x7f),
    ("f17", 0x80),
    ("f18", 0x81),
    ("f19", 0x82),
    ("f20", 0x83),
    ("f21", 0x84),
    ("f22", 0x85),
    ("f23", 0x86),
    ("f24", 0x87),
];

const MODIFIER_KEYS: &[(&str, u16)] = &[
    ("ctrl", 0x11),
    ("control", 0x11),
    ("alt", 0x12),
    ("shift", 0x10),
    ("win", 0x5b),
    ("meta", 0x5b),
];

const VK_SHIFT: u16 = 0x10;
const VK_SPACE: u16 = 0x20;

/// A raw key of `input.keyraw`: `{code, vk, scan (low byte), ext (E0 prefix), vkMode}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawKey {
    pub(crate) code: String,
    pub(crate) vk: u16,
    pub(crate) scan: u16,
    pub(crate) ext: bool,
    pub(crate) vk_mode: bool,
}

impl RawKey {
    /// `{vk, scan, ext, vkMode}`: one key of the helper's `release`.
    pub(crate) fn release_arg(&self) -> Value {
        json!({"vk": self.vk, "scan": self.scan, "ext": self.ext, "vkMode": self.vk_mode})
    }
}

/// `resolveKeyCode`: `unknown key code: <code, 64 units>` outside the table.
pub(crate) fn resolve_key_code(code: &str) -> Result<RawKey, String> {
    let found = KEY_CODE_TABLE.iter().find(|(c, ..)| *c == code);
    match found {
        Some(&(c, vk, scan, vk_mode)) => Ok(RawKey {
            code: c.to_string(),
            vk,
            scan: scan & 0xff,
            ext: scan > 0xff,
            vk_mode,
        }),
        None => Err(format!("unknown key code: {}", js_slice(code, 64))),
    }
}

/// What `input.key` injects: a virtual key, or a character the helper maps through the
/// active keyboard layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KeyTarget {
    Vk(u16),
    Char(String),
}

/// `resolveKey`: `{vk, mods}` or `{char, mods}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedKey {
    pub(crate) target: KeyTarget,
    pub(crate) mods: Vec<u16>,
}

impl ResolvedKey {
    /// In Node's key order (the `[dryrun]` line).
    pub(crate) fn to_ovalue(&self) -> OValue {
        let mods = OValue::Arr(self.mods.iter().map(|m| onum(f64::from(*m))).collect());
        match &self.target {
            KeyTarget::Vk(vk) => obj(vec![("vk", onum(f64::from(*vk))), ("mods", mods)]),
            KeyTarget::Char(c) => obj(vec![("char", ostr(c)), ("mods", mods)]),
        }
    }

    /// The helper's `key` arguments.
    pub(crate) fn to_value(&self) -> Value {
        jsonfile::to_value(&self.to_ovalue())
    }
}

fn named_key(name: &str) -> Option<u16> {
    let lower = name.to_lowercase();
    let hit = NAMED_KEYS.iter().find(|(n, _)| *n == lower);
    hit.map(|(_, vk)| *vk)
}

fn modifier(m: &Value) -> Option<u16> {
    let lower = m.as_str()?.to_lowercase();
    let hit = MODIFIER_KEYS.iter().find(|(n, _)| *n == lower);
    hit.map(|(_, vk)| *vk)
}

/// `vk = base_vk + (c - base)` for a character of an ASCII range.
fn offset_vk(base_vk: u16, c: char, base: char) -> u16 {
    let off = u32::from(c).saturating_sub(u32::from(base));
    base_vk + u16::try_from(off).unwrap_or(0)
}

/// `resolveKey(key, mods)` (screen.js:243-268): a single a–z/0–9/space is a virtual key, an
/// uppercase A–Z adds shift, a control character is refused, any other single character goes
/// as `{char}`; longer keys are named keys.
pub(crate) fn resolve_key(
    key: Option<&Value>,
    mods: Option<&Value>,
) -> Result<ResolvedKey, DoorError> {
    let key = match key {
        Some(Value::String(s)) if !s.is_empty() => s.as_str(),
        _ => return Err(invalid("key must be a non-empty string")),
    };
    let list: &[Value] = match mods {
        None | Some(Value::Null) => &[],
        Some(Value::Array(items)) => items,
        Some(_) => return Err(invalid("mods must be an array")),
    };
    let mut mod_vks: Vec<u16> = Vec::new();
    for m in list {
        let Some(vk) = modifier(m) else {
            let text = jsonfile::from_value(m).js_string();
            let msg = format!("unknown modifier: {text} (ctrl|alt|shift|win)");
            return Err(invalid(&msg));
        };
        if !mod_vks.contains(&vk) {
            mod_vks.push(vk);
        }
    }
    let mut chars = key.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        let target = match c {
            'a'..='z' => KeyTarget::Vk(offset_vk(0x41, c, 'a')),
            'A'..='Z' => {
                if !mod_vks.contains(&VK_SHIFT) {
                    mod_vks.push(VK_SHIFT);
                }
                KeyTarget::Vk(offset_vk(0x41, c, 'A'))
            }
            '0'..='9' => KeyTarget::Vk(offset_vk(0x30, c, '0')),
            ' ' => KeyTarget::Vk(VK_SPACE),
            '\u{0}'..='\u{1f}' | '\u{7f}' => {
                return Err(invalid("key must not be a control character"));
            }
            other => KeyTarget::Char(other.to_string()),
        };
        return Ok(ResolvedKey {
            target,
            mods: mod_vks,
        });
    }
    match named_key(key) {
        Some(vk) => Ok(ResolvedKey {
            target: KeyTarget::Vk(vk),
            mods: mod_vks,
        }),
        None => Err(invalid(&format!("unknown key: {key}"))),
    }
}

// ---- coordinates -------------------------------------------------------------------------

/// A monitor's rectangle in virtual-desktop pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Rect {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) width: f64,
    pub(crate) height: f64,
}

/// The rectangle of a helper monitor object (`{index, name, x, y, width, height, primary}`).
pub(crate) fn rect_of(monitor: &Value) -> Rect {
    let n = |k: &str| monitor.get(k).and_then(Value::as_f64).unwrap_or(f64::NAN);
    Rect {
        x: n("x"),
        y: n("y"),
        width: n("width"),
        height: n("height"),
    }
}

/// `toDesktopPixels`: normalized 0..1 → the absolute pixel inside the monitor (floored, clamped).
pub(crate) fn to_desktop_pixels(m: Rect, x: f64, y: f64) -> (f64, f64) {
    let px = m.x + clamp((clamp(x, 0.0, 1.0) * m.width).floor(), 0.0, m.width - 1.0);
    let py = m.y + clamp((clamp(y, 0.0, 1.0) * m.height).floor(), 0.0, m.height - 1.0);
    (px, py)
}

/// `virtualDesktop`: the bounding box of every monitor, what monitor -1 captures.
pub(crate) fn virtual_desktop(monitors: &[Value]) -> Value {
    let (mut l, mut t) = (f64::INFINITY, f64::INFINITY);
    let (mut r, mut b) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    for m in monitors {
        let rect = rect_of(m);
        l = l.min(rect.x);
        t = t.min(rect.y);
        r = r.max(rect.x + rect.width);
        b = b.max(rect.y + rect.height);
    }
    json!({"index": -1, "name": "All displays", "x": num(l), "y": num(t), "width": num(r - l),
        "height": num(b - t), "primary": false})
}

#[cfg(test)]
mod tests {
    use super::*;

    const VECTORS: &str = include_str!("../../../agent/test/vectors/keys.json");

    fn raw_json(k: &RawKey) -> Value {
        json!({"code": k.code, "vk": k.vk, "scan": k.scan, "ext": k.ext, "vkMode": k.vk_mode})
    }

    #[test]
    fn the_shared_key_vectors() {
        let v: Value = serde_json::from_str(VECTORS).unwrap();
        let table = v["keyCodes"].as_array().unwrap();
        assert_eq!(table.len(), KEY_CODE_TABLE.len());
        for t in table {
            let code = t["code"].as_str().unwrap();
            assert_eq!(raw_json(&resolve_key_code(code).unwrap()), *t, "{code}");
        }
        let named = v["namedKeys"].as_object().unwrap();
        assert_eq!(named.len(), NAMED_KEYS.len());
        for (name, vk) in named {
            assert_eq!(named_key(name).map(u64::from), vk.as_u64(), "{name}");
        }
        for (name, vk) in v["modifiers"].as_object().unwrap() {
            let k = resolve_key(Some(&json!("a")), Some(&json!([name]))).unwrap();
            let first = k.mods.first().copied().map(u64::from);
            assert_eq!(first, vk.as_u64(), "{name}");
        }
        let cases = v["cases"].as_array().unwrap();
        assert!(cases.len() > 30);
        for case in cases {
            match case["fn"].as_str().unwrap() {
                "resolveKeyCode" => match resolve_key_code(case["code"].as_str().unwrap()) {
                    Ok(k) => assert_eq!(raw_json(&k), case["out"], "{case}"),
                    Err(e) => assert_eq!(e, case["error"].as_str().unwrap(), "{case}"),
                },
                "resolveKey" => {
                    let mods = case.get("mods").filter(|m| !m.is_null());
                    match resolve_key(case.get("key"), mods) {
                        Ok(k) => assert_eq!(k.to_value(), case["out"], "{case}"),
                        Err(e) => assert_eq!(e.message, case["error"].as_str().unwrap(), "{case}"),
                    }
                }
                "toDesktopPixels" => {
                    let m = rect_of(&case["monitor"]);
                    let x = case["x"].as_f64().unwrap();
                    let y = case["y"].as_f64().unwrap();
                    let (px, py) = to_desktop_pixels(m, x, y);
                    assert_eq!(json!({"x": num(px), "y": num(py)}), case["out"], "{case}");
                }
                "virtualDesktop" => {
                    let list = case["monitors"].as_array().unwrap();
                    assert_eq!(virtual_desktop(list), case["out"], "{case}");
                }
                other => panic!("unknown vector case {other}"),
            }
        }
    }

    #[test]
    fn dry_run_order_of_a_resolved_key() {
        let k = resolve_key(Some(&json!("Z")), Some(&json!(["ctrl"]))).unwrap();
        let text = crate::params::compact(&k.to_ovalue());
        assert_eq!(text, r#"{"vk":90,"mods":[17,16]}"#);
        let k = resolve_key(Some(&json!("/")), None).unwrap();
        let text = crate::params::compact(&k.to_ovalue());
        assert_eq!(text, r#"{"char":"/","mods":[]}"#);
        let raw = resolve_key_code("NumpadEnter").unwrap();
        let got = (raw.vk, raw.scan, raw.ext, raw.vk_mode);
        assert_eq!(got, (0x0d, 0x1c, true, false));
        let want = json!({"vk": 13, "scan": 28, "ext": true, "vkMode": false});
        assert_eq!(raw.release_arg(), want);
    }
}
