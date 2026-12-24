//! Demo mode (m67 §5.7; demo.js): the fixed identity and machine `sys.info` reports, and the
//! stand-in helper that serves the bundled demo desktop. It never starts PowerShell and never
//! reads the real screen, clipboard or process list; demo mode is always dry-run.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use regex::Regex;
use serde_json::{json, Value};

use crate::jsonfile::js_number;
use crate::params::{js_integer, num, number_or_zero, truthy};
use crate::util::lock;

/// The identity demo mode shows instead of this PC's.
pub(crate) const DEMO_HOSTNAME: &str = "DEV-PC";
pub(crate) const DEMO_USER: &str = "you";
pub(crate) const DEMO_IPS: [&str; 2] = ["100.101.102.103", "10.0.0.24"];

/// The sample machine `sys.info` reports in demo mode (CPU load stays live).
pub(crate) struct DemoSystem {
    pub(crate) os: &'static str,
    pub(crate) release: &'static str,
    pub(crate) arch: &'static str,
    pub(crate) cpu_model: &'static str,
    pub(crate) cpu_count: u64,
    pub(crate) mem_total: f64,
    pub(crate) mem_free: f64,
    pub(crate) uptime_sec: u64,
}

pub(crate) const DEMO_SYSTEM: DemoSystem = DemoSystem {
    os: "Windows 11 Pro",
    release: "10.0.26100",
    arch: "x64",
    cpu_model: "12th Gen Intel(R) Core(TM) i7-12700H",
    cpu_count: 20,
    mem_total: 32.0 * 1_073_741_824.0,
    mem_free: 13.6 * 1_073_741_824.0,
    uptime_sec: 3 * 86_400 + 4 * 3600 + 12 * 60,
};

/// `[name, memMB, cpuSec, title]` of the demo process list (pids 4120 + i × 132).
const DEMO_PROCESSES: &[(&str, f64, f64, &str)] = &[
    (
        "Code",
        612.4,
        412.6,
        "server.ts - my-app - Visual Studio Code",
    ),
    ("chrome", 488.1, 201.3, "localhost:5173 - Google Chrome"),
    ("node", 156.7, 88.4, ""),
    ("MsMpEng", 141.2, 640.2, ""),
    ("explorer", 118.9, 75.1, ""),
    ("pwsh", 92.3, 12.8, ""),
    ("Code", 88.6, 61.9, ""),
    ("dwm", 81.4, 302.7, ""),
    ("tailscaled", 46.2, 31.5, ""),
    ("WindowsTerminal", 44.8, 9.6, "my-app"),
    ("node", 41.5, 22.3, ""),
    ("svchost", 38.2, 55.1, ""),
    ("SearchHost", 33.7, 7.4, ""),
    ("Spotify", 31.9, 18.2, "Lo-fi beats"),
    ("ShellExperienceHost", 22.4, 3.1, ""),
    ("RuntimeBroker", 14.6, 2.2, ""),
    ("conhost", 9.8, 0.6, ""),
];

/// `TERMPOCKET_DEMO` (or the pre-rename `VSCONTROL_DEMO`, when the first is unset) is `1`,
/// `true` or `yes` (any case). Read at call time.
pub(crate) fn is_demo() -> bool {
    let v = std::env::var_os("TERMPOCKET_DEMO").or_else(|| std::env::var_os("VSCONTROL_DEMO"));
    let v = v.map(|v| v.to_string_lossy().to_lowercase());
    matches!(v.as_deref(), Some("1" | "true" | "yes"))
}

/// What `auth`, pairing and the sync device name show (M7): this PC's hostname and user, or
/// `DEV-PC` / `you` in demo mode.
pub(crate) fn identity() -> (String, String) {
    if is_demo() {
        return (DEMO_HOSTNAME.to_string(), DEMO_USER.to_string());
    }
    let info = crate::sysinfo::os_info();
    (info.hostname, info.user)
}

fn demo_only(op: &str) -> String {
    format!("demo mode: \"{op}\" is not available (input and actions are dry-run)")
}

fn demo_monitor() -> Value {
    json!({"index": 0, "name": "\\\\.\\DISPLAY1", "x": 0, "y": 0, "width": 1920, "height": 1080,
        "primary": true})
}

fn demo_pointer() -> Value {
    json!({"x": 0.585, "y": 0.405, "visible": true})
}

fn demo_processes() -> Value {
    let list: Vec<Value> = DEMO_PROCESSES
        .iter()
        .zip(0u64..)
        .map(|(&(name, mem_mb, cpu_sec, title), i)| {
            let mem = (mem_mb * 1024.0 * 1024.0).round();
            json!({"pid": 4120 + i * 132, "name": name, "mem": num(mem), "cpuSec": cpu_sec,
                "title": title})
        })
        .collect();
    Value::Array(list)
}

/// One demo desktop image `desktop-<w>x<h>.jpg`.
struct Image {
    file: PathBuf,
    width: u64,
    height: u64,
}

/// The demo desktop images of `dir`, widest first.
fn demo_images(dir: &Path) -> Vec<Image> {
    let Ok(re) = Regex::new(r"(?i)^desktop-([0-9]+)x([0-9]+)\.jpe?g$") else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        let Some(m) = re.captures(&name) else {
            continue;
        };
        let width = m[1].parse::<u64>().unwrap_or(0);
        let height = m[2].parse::<u64>().unwrap_or(0);
        out.push(Image {
            file: dir.join(&name),
            width,
            height,
        });
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.width));
    out
}

/// The helper of demo mode (demo.js `createDemoHelper`).
pub(crate) struct DemoHelper {
    images: Vec<Image>,
    /// file → (base64 data, hash)
    cache: Mutex<HashMap<PathBuf, (String, String)>>,
}

impl DemoHelper {
    /// Without a folder (the app) or images, `grab` is refused like every other action.
    pub(crate) fn new(dir: Option<&Path>) -> DemoHelper {
        DemoHelper {
            images: dir.map(demo_images).unwrap_or_default(),
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// The widest image not wider than `max_width` (else the narrowest one).
    fn pick(&self, max_width: f64) -> Option<&Image> {
        // `max_width` is never NaN (`Number(…) || 0`).
        let fits = |i: &&Image| max_width <= 0.0 || (i.width as f64) <= max_width;
        self.images.iter().find(fits).or_else(|| self.images.last())
    }

    fn load(&self, img: &Image) -> Result<(String, String), String> {
        if let Some(hit) = lock(&self.cache).get(&img.file) {
            return Ok(hit.clone());
        }
        let bytes = std::fs::read(&img.file).map_err(|e| e.to_string())?;
        let digest = sha1(&bytes);
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let loaded = (STANDARD.encode(&bytes), hex[..16].to_string());
        lock(&self.cache).insert(img.file.clone(), loaded.clone());
        Ok(loaded)
    }

    fn grab(&self, a: &Value) -> Result<Value, String> {
        let monitor = js_integer(a.get("monitor")).unwrap_or(0.0);
        if monitor != 0.0 && monitor != -1.0 {
            return Err(format!("no such monitor: {} (have 1)", js_number(monitor)));
        }
        let Some(img) = self.pick(number_or_zero(a.get("maxWidth"))) else {
            return Err(demo_only("grab"));
        };
        let (data, hash) = self.load(img)?;
        let mut r = json!({"monitor": num(monitor), "x": 0, "y": 0, "srcWidth": 1920,
            "srcHeight": 1080, "width": img.width, "height": img.height, "hash": hash,
            "pointer": demo_pointer(), "ms": {"cap": 0, "hash": 0}});
        let last = a.get("lastHash");
        if truthy(last) && last.and_then(Value::as_str) == Some(hash.as_str()) {
            r["unchanged"] = Value::Bool(true);
        } else {
            r["unchanged"] = Value::Bool(false);
            r["data"] = Value::String(data);
        }
        Ok(r)
    }

    /// One helper op: the fixed samples of demo.js, the demo desktop for `grab`.
    pub(crate) fn call(&self, op: &str, a: &Value) -> Result<Value, String> {
        match op {
            "ping" => Ok(json!({"pong": true})),
            "monitors" => Ok(Value::Array(vec![demo_monitor()])),
            "cursor" => {
                let monitor = num(number_or_zero(a.get("monitor")));
                Ok(json!({"monitor": monitor, "pointer": demo_pointer()}))
            }
            "grab" => self.grab(a),
            "battery" => Ok(json!({"percent": 84, "charging": true})),
            "procs" => Ok(demo_processes()),
            "clipGet" => Ok(json!({"hasText": true, "text": "npm run dev",
                "formats": ["UnicodeText", "Text"]})),
            other => Err(demo_only(other)),
        }
    }
}

/// SHA-1 (FIPS 180-4): only the demo frames' hash needs it (`sha1` hex, first 16 characters, as
/// demo.js computes it); no dependency for that.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bits = u64::try_from(data.len()).unwrap_or(0).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for block in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (slot, word) in w.iter_mut().zip(block.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            let v = w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16];
            w[i] = v.rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        for (slot, v) in h.iter_mut().zip([a, b, c, d, e]) {
            *slot = slot.wrapping_add(v);
        }
    }
    let mut out = [0u8; 20];
    for (chunk, v) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        *chunk = v.to_be_bytes();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn sha1_vectors() {
        let want = "a9993e364706816aba3e25717850c26c9cd0d89d";
        assert_eq!(hex(&sha1(b"abc")), want);
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        let long = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        assert_eq!(hex(&sha1(long)), "84983e441c3bd26ebaae4aa1f95129e5e54670f1");
    }

    #[test]
    fn samples_and_refusals() {
        let d = DemoHelper::new(None);
        assert_eq!(d.call("ping", &json!({})).unwrap(), json!({"pong": true}));
        let monitors = d.call("monitors", &json!({})).unwrap();
        assert_eq!(monitors[0]["name"], "\\\\.\\DISPLAY1");
        let procs = d.call("procs", &json!({})).unwrap();
        assert_eq!(procs.as_array().unwrap().len(), 17);
        assert_eq!(procs[1]["pid"], 4252);
        assert_eq!(procs[0]["mem"], 642_147_942u64); // Math.round(612.4 * 1024 * 1024), as demo.js
        let cursor = d.call("cursor", &json!({"monitor": -1})).unwrap();
        assert_eq!(cursor["monitor"], -1);
        let want = "demo mode: \"grab\" is not available (input and actions are dry-run)";
        assert_eq!(d.call("grab", &json!({})).unwrap_err(), want);
        let want = "demo mode: \"mouse\" is not available (input and actions are dry-run)";
        assert_eq!(d.call("mouse", &json!({})).unwrap_err(), want);
        assert_eq!(DEMO_SYSTEM.mem_free, 14_602_888_806.4);
    }

    #[test]
    fn the_demo_desktop() {
        let dir = std::env::temp_dir().join(format!("tp-door-demo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("desktop-1920x1080.jpg"), b"big").unwrap();
        std::fs::write(dir.join("DESKTOP-1280x720.JPEG"), b"small").unwrap();
        std::fs::write(dir.join("desktop-x.jpg"), b"no").unwrap();
        let d = DemoHelper::new(Some(&dir));
        let p = json!({"monitor": 0, "maxWidth": 1280});
        let r = d.call("grab", &p).unwrap();
        assert_eq!(r["width"], 1280);
        assert_eq!(r["height"], 720);
        assert_eq!(r["data"], STANDARD.encode(b"small"));
        assert_eq!(r["hash"], hex(&sha1(b"small"))[..16]);
        assert_eq!(r["unchanged"], false);
        let again = json!({"maxWidth": 1000, "lastHash": r["hash"]});
        let r2 = d.call("grab", &again).unwrap();
        assert_eq!(r2["unchanged"], true, "the narrowest when none fits");
        assert!(r2.get("data").is_none());
        let r3 = d.call("grab", &json!({"maxWidth": 0})).unwrap();
        assert_eq!(r3["width"], 1920, "no limit: the widest");
        let err = d.call("grab", &json!({"monitor": 2})).unwrap_err();
        assert_eq!(err, "no such monitor: 2 (have 1)");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
