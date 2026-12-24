//! The system methods (m67 §5.3; system.js:139-301): `sys.info`, `proc.list`, `proc.kill`,
//! `power`, `clip.get`, `clip.set`, `sys.open`, and `door.clipFormats` (the clipboard format
//! names vscodeHub's `clipboard.info` hands out, index.js:339-358). Native work goes through the
//! windows helper; the state-changing methods are recorded instead of run in dry-run mode.

use std::cmp::Ordering;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::demo::{is_demo, DEMO_HOSTNAME, DEMO_IPS, DEMO_SYSTEM, DEMO_USER};
use crate::door::Reply;
use crate::helper::{DryRun, Helper};
use crate::jsonfile::{self, OValue};
use crate::log::Log;
use crate::params::{
    absent, invalid, js_integer, js_round, num, number_or_zero, obj, onum, opt_enum, opt_integer,
    ostr, params_object, plain,
};
use crate::power::{self, PowerCommand, POWER_ACTIONS};
use crate::sysinfo;
use crate::util::{js_len, js_trim};

const PROC_SORTS: &[&str] = &["mem", "cpu", "name"];
const CLIP_MAX_CHARS: usize = 4 * 1024 * 1024;
const OPEN_MAX_CHARS: usize = 4096;
const CPU_SAMPLE: Duration = Duration::from_millis(500);
/// Actions that end the session or the network answer the phone first.
const DEFERRED_ACTION: Duration = Duration::from_millis(400);
const SECS_3: Duration = Duration::from_secs(3);
const SECS_10: Duration = Duration::from_secs(10);
const SECS_15: Duration = Duration::from_secs(15);
const SECS_20: Duration = Duration::from_secs(20);

/// The pids `proc.kill` refuses (looked up per call).
pub(crate) type PidsFn = Arc<dyn Fn() -> Vec<u32> + Send + Sync>;

/// The methods this module answers.
pub(crate) const METHODS: &[&str] = &[
    "sys.info",
    "proc.list",
    "proc.kill",
    "power",
    "clip.get",
    "clip.set",
    "sys.open",
    "door.clipFormats",
];

/// The system methods.
pub(crate) struct System {
    helper: Arc<Helper>,
    dry: Arc<DryRun>,
    log: Log,
    /// The host and the engines (`refusing to kill the TermPocket agent`).
    agent_pids: PidsFn,
    /// The live termpocket-ptyd (D15; reads tp-services' files: called off the workers).
    terminal_pids: PidsFn,
}

impl System {
    pub(crate) fn new(
        helper: Arc<Helper>,
        dry: Arc<DryRun>,
        log: &Log,
        agent_pids: PidsFn,
        terminal_pids: PidsFn,
    ) -> System {
        System {
            helper,
            dry,
            log: log.scope("system"),
            agent_pids,
            terminal_pids,
        }
    }

    /// One method of [`METHODS`] (`None`: not one of them).
    pub(crate) async fn call(&self, m: &str, p: Value) -> Option<Reply> {
        let reply = match m {
            "sys.info" => self.info().await,
            "proc.list" => self.proc_list(p).await,
            "proc.kill" => self.proc_kill(p).await,
            "power" => self.power(p).await,
            "clip.get" => self.clip_get().await,
            "clip.set" => self.clip_set(p).await,
            "sys.open" => self.open(p).await,
            "door.clipFormats" => self.clip_formats().await,
            _ => return None,
        };
        Some(reply)
    }

    async fn helper_call(&self, op: &str, args: Value, timeout: Duration) -> Reply {
        self.helper.call(op, args, timeout).await.map_err(plain)
    }

    /// A helper op whose failure only degrades `sys.info`.
    async fn safe_helper(&self, op: &str, fallback: Value) -> Value {
        match self.helper.call(op, json!({}), SECS_10).await {
            Ok(v) => v,
            Err(e) => {
                self.log.warn(&format!("{op} unavailable: {e}"));
                fallback
            }
        }
    }

    async fn info(&self) -> Reply {
        let stat = tokio::task::spawn_blocking(sysinfo::os_info);
        let battery = self.safe_helper("battery", Value::Null);
        let monitors = self.safe_helper("monitors", json!([]));
        let (cpu_load, battery, monitors, stat) =
            tokio::join!(sample_cpu_load(), battery, monitors, stat);
        let stat = stat.map_err(|e| plain(format!("sys.info failed: {e}")))?;
        let battery = match battery.get("percent") {
            Some(Value::Number(percent)) => {
                let charging = crate::params::truthy(battery.get("charging"));
                json!({"percent": percent, "charging": charging})
            }
            _ => Value::Null,
        };
        let monitors = if monitors.is_array() {
            monitors
        } else {
            json!([])
        };
        let mut info = json!({
            "hostname": stat.hostname,
            "user": stat.user,
            "os": stat.os,
            "release": stat.release,
            "arch": stat.arch,
            "uptimeSec": stat.uptime_sec,
            "cpuModel": stat.cpu_model,
            "cpuCount": stat.cpu_count,
            "cpuLoad": num(cpu_load),
            "memTotal": stat.mem_total,
            "memFree": stat.mem_free,
            "battery": battery,
            "ips": stat.ips,
            "monitors": monitors,
        });
        if is_demo() {
            let d = &DEMO_SYSTEM;
            let demo = [
                ("hostname", json!(DEMO_HOSTNAME)),
                ("user", json!(DEMO_USER)),
                ("os", json!(d.os)),
                ("release", json!(d.release)),
                ("arch", json!(d.arch)),
                ("uptimeSec", json!(d.uptime_sec)),
                ("cpuModel", json!(d.cpu_model)),
                ("cpuCount", json!(d.cpu_count)),
                ("memTotal", num(d.mem_total)),
                ("memFree", num(d.mem_free)),
                ("ips", json!(DEMO_IPS)),
            ];
            for (k, v) in demo {
                info[k] = v;
            }
        }
        Ok(info)
    }

    async fn proc_list(&self, p: Value) -> Reply {
        let p = params_object(p);
        let sort = opt_enum(&p, "sort", PROC_SORTS, Some("mem"))?;
        let limit = opt_integer(&p, "limit", 150, 1, 10_000)?;
        let raw = self.helper_call("procs", json!({}), SECS_20).await?;
        let mut list: Vec<Proc> = raw
            .as_array()
            .map(|items| items.iter().map(Proc::from_helper).collect())
            .unwrap_or_default();
        match sort {
            "mem" => list.sort_by(|a, b| desc(a.mem_mb, b.mem_mb).then_with(|| by_name(a, b))),
            "cpu" => list.sort_by(|a, b| desc(a.cpu_sec, b.cpu_sec).then_with(|| by_name(a, b))),
            _ => list.sort_by(by_name),
        }
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let out: Vec<Value> = list.iter().take(limit).map(Proc::to_value).collect();
        Ok(Value::Array(out))
    }

    async fn proc_kill(&self, p: Value) -> Reply {
        let p = params_object(p);
        let Some(pid) = js_integer(p.get("pid")).filter(|n| *n > 0.0) else {
            return Err(invalid("pid must be a positive integer"));
        };
        let force_v = p.get("force");
        if !absent(force_v) && !force_v.is_some_and(Value::is_boolean) {
            return Err(invalid("force must be a boolean"));
        }
        let force = force_v == Some(&Value::Bool(true));
        if pid <= 4.0 {
            let shown = jsonfile::js_number(pid);
            return Err(plain(format!("refusing to kill system process {shown}")));
        }
        let own = (pid <= f64::from(u32::MAX)).then_some(pid as u32);
        if let Some(own) = own {
            if (self.agent_pids)().contains(&own) {
                return Err(plain("refusing to kill the TermPocket agent"));
            }
            if self.helper.pid() == Some(own) {
                return Err(plain("refusing to kill the TermPocket helper"));
            }
            let terminal_pids = Arc::clone(&self.terminal_pids);
            let ptyds = tokio::task::spawn_blocking(move || terminal_pids()).await;
            if ptyds.unwrap_or_default().contains(&own) {
                return Err(plain("refusing to kill the TermPocket terminal host"));
            }
        }
        if self.dry.active() {
            let resolved = obj(vec![("pid", onum(pid)), ("force", OValue::Bool(force))]);
            self.dry.record("proc.kill", &p, &resolved);
            return Ok(Value::Bool(true));
        }
        let args = json!({"pid": num(pid), "force": force});
        self.helper_call("kill", args, SECS_15).await?;
        let how = if force { " (force)" } else { "" };
        let shown = jsonfile::js_number(pid);
        self.log.info(&format!("killed pid {shown}{how}"));
        Ok(Value::Bool(true))
    }

    async fn power(&self, p: Value) -> Reply {
        let p = params_object(p);
        let action = opt_enum(&p, "action", POWER_ACTIONS, None)?;
        let Some(cmd) = power::command(action) else {
            let list = POWER_ACTIONS.join("|");
            return Err(invalid(&format!("action must be one of {list}")));
        };
        if self.dry.active() {
            let resolved = if action == "sleep" {
                let fallback = obj(vec![("file", ostr(&cmd.file)), ("args", oargs(&cmd))]);
                let (a, via) = (ostr(action), ostr("helper:suspend"));
                obj(vec![("action", a), ("via", via), ("fallback", fallback)])
            } else {
                let (a, file, args) = (ostr(action), ostr(&cmd.file), oargs(&cmd));
                obj(vec![("action", a), ("file", file), ("args", args)])
            };
            self.dry.record("power", &p, &resolved);
            return Ok(Value::Bool(true));
        }
        self.log.info(&format!("power action: {action}"));
        if action == "sleep" {
            // The helper answers at once and suspends a little later, so this answer gets out.
            let delay = json!({"delayMs": DEFERRED_ACTION.as_millis() as u64});
            if let Err(e) = self.helper.call("suspend", delay, SECS_10).await {
                let text = format!("helper suspend failed ({e}); falling back to rundll32");
                self.log.warn(&text);
                let log = self.log.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(DEFERRED_ACTION).await;
                    if let Err(e) = power::run(&cmd).await {
                        log.error(&format!("sleep failed: {}", e.message));
                    }
                });
            }
            return Ok(Value::Bool(true));
        }
        if action == "logoff" || action == "hibernate" {
            // Logging off ends this process: answer first.
            let log = self.log.clone();
            tokio::spawn(async move {
                tokio::time::sleep(DEFERRED_ACTION).await;
                if let Err(e) = power::run(&cmd).await {
                    let text = power::command_error(action, &e);
                    log.error(&format!("{action} failed: {text}"));
                }
            });
            return Ok(Value::Bool(true));
        }
        match power::run(&cmd).await {
            Ok(()) => Ok(Value::Bool(true)),
            // Nothing to cancel: that is the wanted end state.
            Err(e) if action == "cancel" && power::nothing_to_cancel(&e) => Ok(Value::Bool(true)),
            Err(e) => Err(plain(power::command_error(action, &e))),
        }
    }

    async fn clip_get(&self) -> Reply {
        let r = self.helper_call("clipGet", json!({}), SECS_10).await?;
        let text = r.get("text").and_then(Value::as_str).unwrap_or_default();
        Ok(json!({ "text": text }))
    }

    async fn clip_set(&self, p: Value) -> Reply {
        let p = params_object(p);
        let Some(text) = p.get("text").and_then(Value::as_str) else {
            return Err(invalid("text must be a string"));
        };
        let length = js_len(text);
        if length > CLIP_MAX_CHARS {
            let msg = format!("text is too long (max {CLIP_MAX_CHARS} characters)");
            return Err(invalid(&msg));
        }
        if self.dry.active() {
            let resolved = obj(vec![("length", onum(length as f64))]);
            let params = json!({ "length": length });
            self.dry.record("clip.set", &params, &resolved);
            return Ok(Value::Bool(true));
        }
        let args = json!({ "text": text });
        self.helper_call("clipSet", args, SECS_10).await?;
        Ok(Value::Bool(true))
    }

    async fn open(&self, p: Value) -> Reply {
        let p = params_object(p);
        let Some(raw) = p.get("target").and_then(Value::as_str) else {
            return Err(invalid("target must be a string"));
        };
        let target = js_trim(raw);
        if target.is_empty() {
            return Err(invalid("target must not be empty"));
        }
        if js_len(target) > OPEN_MAX_CHARS {
            let msg = format!("target is too long (max {OPEN_MAX_CHARS} characters)");
            return Err(invalid(&msg));
        }
        if target.chars().any(|c| u32::from(c) < 0x20) {
            return Err(invalid("target must not contain control characters"));
        }
        if self.dry.active() {
            let resolved = obj(vec![("target", ostr(target))]);
            self.dry.record("sys.open", &p, &resolved);
            return Ok(Value::Bool(true));
        }
        let args = json!({ "target": target });
        self.helper_call("open", args, SECS_15).await?;
        self.log.info(&format!("opened {target}"));
        Ok(Value::Bool(true))
    }

    /// `{formats, restorable}`: the format names only, never the text.
    async fn clip_formats(&self) -> Reply {
        let r = self.helper_call("clipGet", json!({}), SECS_3).await?;
        Ok(clip_formats_of(&r))
    }
}

/// vscodeHub.js `clipboard.info`: the string formats (200 at most), and whether a text-only
/// restore brings the clipboard back faithfully.
fn clip_formats_of(r: &Value) -> Value {
    let formats: Vec<&str> = r
        .get("formats")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).take(200).collect())
        .unwrap_or_default();
    let restorable = formats.iter().all(|f| restorable_format(f));
    json!({"formats": formats, "restorable": restorable})
}

/// vscodeHub.js `RESTORABLE_CLIP_FORMATS`: `^(UnicodeText|…|Chromium internal source .*)$`.
fn restorable_format(f: &str) -> bool {
    const NAMES: &[&str] = &[
        "UnicodeText",
        "Text",
        "OEMText",
        "Locale",
        "System.String",
        "CanIncludeInClipboardHistory",
        "CanUploadToCloudClipboard",
        "ExcludeClipboardContentFromMonitorProcessing",
    ];
    if NAMES.contains(&f) {
        return true;
    }
    // JavaScript's `.` stops at line terminators.
    let line_end = |c: char| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}');
    f.strip_prefix("Chromium internal source ")
        .is_some_and(|rest| !rest.contains(line_end))
}

fn oargs(cmd: &PowerCommand) -> OValue {
    OValue::Arr(cmd.args.iter().copied().map(ostr).collect())
}

/// CPU load over [`CPU_SAMPLE`] (0 when the system does not say).
async fn sample_cpu_load() -> f64 {
    let a = sysinfo::cpu_times();
    tokio::time::sleep(CPU_SAMPLE).await;
    let b = sysinfo::cpu_times();
    match (a, b) {
        (Some(a), Some(b)) => sysinfo::cpu_load(a, b),
        _ => 0.0,
    }
}

/// One row of `proc.list`.
#[derive(Debug, Clone, PartialEq)]
struct Proc {
    /// As the helper said (absent: left out, as JavaScript's `undefined`).
    pid: Option<Value>,
    name: String,
    mem_mb: f64,
    cpu_sec: f64,
    title: String,
}

fn round1(n: f64) -> f64 {
    js_round(n * 10.0) / 10.0
}

impl Proc {
    fn from_helper(x: &Value) -> Proc {
        let name = match x.get("name") {
            None | Some(Value::Null) => String::new(),
            Some(v) => js_string(v),
        };
        Proc {
            pid: x.get("pid").cloned(),
            name,
            mem_mb: round1(number_or_zero(x.get("mem")) / (1024.0 * 1024.0)),
            cpu_sec: round1(number_or_zero(x.get("cpuSec"))),
            title: x
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }
    }

    fn to_value(&self) -> Value {
        let mut row = json!({"name": self.name, "memMB": num(self.mem_mb),
            "cpuSec": num(self.cpu_sec), "title": self.title});
        if let Some(pid) = &self.pid {
            row["pid"] = pid.clone();
        }
        row
    }

    fn pid_number(&self) -> f64 {
        let pid = self.pid.as_ref();
        pid.and_then(Value::as_f64).unwrap_or(f64::NAN)
    }
}

/// An element in `String(array)`: null prints as nothing.
fn element_string(v: &Value) -> String {
    if v.is_null() {
        String::new()
    } else {
        js_string(v)
    }
}

/// `String(v)` of a JSON value.
fn js_string(v: &Value) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => jsonfile::number_text(n),
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(element_string).collect();
            parts.join(",")
        }
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// `b - a` as a sort order (largest first; NaN ties).
fn desc(a: f64, b: f64) -> Ordering {
    b.partial_cmp(&a).unwrap_or(Ordering::Equal)
}

/// `a.name.localeCompare(b.name, undefined, {sensitivity: 'base'}) || a.pid - b.pid`. The
/// collation is approximated: case-insensitive, and (as ICU's root order) whitespace and
/// punctuation before digits before letters.
fn by_name(a: &Proc, b: &Proc) -> Ordering {
    let names = collate(&a.name).cmp(collate(&b.name));
    names.then_with(|| {
        let (x, y) = (a.pid_number(), b.pid_number());
        x.partial_cmp(&y).unwrap_or(Ordering::Equal)
    })
}

fn collate(name: &str) -> impl Iterator<Item = (u8, char)> + '_ {
    name.chars().flat_map(char::to_lowercase).map(|c| {
        let class = if c.is_alphabetic() {
            2
        } else if c.is_numeric() {
            1
        } else {
            0
        };
        (class, c)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helper::OpFuture;

    type Lines = Arc<std::sync::Mutex<Vec<String>>>;
    type Calls = Arc<std::sync::Mutex<Vec<(String, Value)>>>;

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn logger() -> (Log, Lines) {
        let lines: Lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&lines);
        let sink = move |l: &str| seen.lock().unwrap().push(l.to_string());
        (Log::with_debug(Arc::new(sink), true), lines)
    }

    /// A system over a scripted helper; `calls` sees every helper op.
    fn system(dry: bool) -> (System, Calls, Lines) {
        let (log, lines) = logger();
        let calls: Calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        let script: crate::helper::ScriptFn = Arc::new(
            move |op: String, args: Value| -> OpFuture {
                seen.lock().unwrap().push((op.clone(), args));
                Box::pin(async move {
                    match op.as_str() {
                        "procs" => Ok(json!([
                            {"pid": 9, "name": "beta", "mem": 3_145_728, "cpuSec": 2.25, "title": 5},
                            {"pid": 7, "name": "Alpha", "mem": 3_145_728, "cpuSec": 9},
                            {"pid": 8, "name": "alpha", "mem": "x", "cpuSec": null, "title": "T"},
                            {"name": null, "mem": 104_857_600}
                        ])),
                        "clipGet" => Ok(json!({"text": "hi", "formats": ["Text", 3, "PNG"]})),
                        "battery" => Err("no battery".to_string()),
                        "monitors" => Ok(json!([{"index": 0}])),
                        _ => Ok(Value::Bool(true)),
                    }
                })
            },
        );
        let helper = Helper::scripted(script, log.clone());
        let dry_run = Arc::new(DryRun::new(&log));
        dry_run.force(dry);
        let agent: PidsFn = Arc::new(|| vec![4242]);
        let ptyd: PidsFn = Arc::new(|| vec![5151]);
        let system = System::new(helper, dry_run, &log, agent, ptyd);
        (system, calls, lines)
    }

    fn call(s: &System, m: &str, p: Value) -> Reply {
        rt().block_on(s.call(m, p)).unwrap()
    }

    fn ok(s: &System, m: &str, p: Value) -> Value {
        call(s, m, p).unwrap()
    }

    fn err(r: Reply) -> String {
        r.unwrap_err().message
    }

    /// A logged line ends with `end`.
    fn ends(lines: &[String], end: &str) -> bool {
        lines.iter().any(|l| l.ends_with(end))
    }

    #[test]
    fn processes_sorted_and_shaped() {
        let (s, calls, _) = system(false);
        let r = call(&s, "proc.list", json!({})).unwrap();
        let rows = r.as_array().unwrap();
        let names: Vec<&str> = rows.iter().map(|x| x["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["", "Alpha", "beta", "alpha"]);
        let want = json!({"name": "", "memMB": 100, "cpuSec": 0, "title": ""});
        assert_eq!(r[0], want);
        let want = json!({"pid": 7, "name": "Alpha", "memMB": 3, "cpuSec": 9, "title": ""});
        assert_eq!(r[1], want);
        assert_eq!(r[2]["cpuSec"], 2.3);
        let r = call(&s, "proc.list", json!({"sort": "name", "limit": 2})).unwrap();
        let pids: Vec<&Value> = r.as_array().unwrap().iter().map(|x| &x["pid"]).collect();
        assert_eq!(pids, [&Value::Null, &json!(7)]);
        let r = call(&s, "proc.list", json!({"sort": "cpu"})).unwrap();
        assert_eq!(r[0]["pid"], 7);
        assert_eq!(calls.lock().unwrap()[0].0, "procs");
        let e = err(call(&s, "proc.list", json!({"sort": "size"})));
        assert_eq!(e, "invalid params: sort must be one of mem|cpu|name");
        let e = err(call(&s, "proc.list", json!({"limit": 0})));
        assert_eq!(e, "invalid params: limit must be between 1 and 10000");
    }

    #[test]
    fn kill_refusals_in_order() {
        let (s, calls, lines) = system(false);
        let positive = "invalid params: pid must be a positive integer";
        let boolean = "invalid params: force must be a boolean";
        let agent = "refusing to kill the TermPocket agent";
        let host = "refusing to kill the TermPocket terminal host";
        let cases = [
            (json!({"pid": 0}), positive),
            (json!({"pid": 1.5}), positive),
            (json!({"pid": "9"}), positive),
            (json!({"pid": 9, "force": 1}), boolean),
            (json!({"pid": 4}), "refusing to kill system process 4"),
            (json!({"pid": 4242}), agent),
            (json!({"pid": 5151}), host),
        ];
        for (p, want) in cases {
            assert_eq!(err(call(&s, "proc.kill", p.clone())), want, "{p}");
        }
        let none = calls.lock().unwrap().is_empty();
        assert!(none, "nothing reached the helper");
        let p = json!({"pid": 900, "force": true});
        assert_eq!(ok(&s, "proc.kill", p.clone()), true);
        let sent = calls.lock().unwrap().clone();
        assert_eq!(sent, [("kill".to_string(), p)]);
        let lines = lines.lock().unwrap().clone();
        assert!(ends(&lines, "[system] killed pid 900 (force)"));
    }

    #[test]
    fn dry_run_records_and_never_acts() {
        let (s, calls, lines) = system(true);
        let p = json!({"pid": 900, "force": null});
        assert_eq!(ok(&s, "proc.kill", p), true);
        assert_eq!(ok(&s, "power", json!({"action": "sleep"})), true);
        assert_eq!(ok(&s, "power", json!({"action": "lock"})), true);
        assert_eq!(ok(&s, "clip.set", json!({"text": "secret"})), true);
        assert_eq!(ok(&s, "sys.open", json!({"target": "  notepad "})), true);
        assert!(calls.lock().unwrap().is_empty());
        let entries = s.dry.entries();
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[3]["params"], json!({"length": 6}), "never the text");
        let lines = lines.lock().unwrap().clone();
        let has = |want: &str| lines.iter().any(|l| l.contains(want));
        assert!(has("[dryrun] proc.kill {\"pid\":900,\"force\":false}"));
        let sleep = "{\"action\":\"sleep\",\"via\":\"helper:suspend\",\"fallback\":{\"file\":";
        assert!(has(&format!("[dryrun] power {sleep}")));
        let lock = "rundll32.exe\",\"args\":[\"user32.dll,LockWorkStation\"]}";
        assert!(has(lock));
        assert!(has("[dryrun] clip.set {\"length\":6}"));
        assert!(has("[dryrun] sys.open {\"target\":\"notepad\"}"));
        let e = err(call(&s, "power", json!({})));
        let list = "lock|sleep|hibernate|shutdown|restart|logoff|cancel";
        assert_eq!(e, format!("invalid params: action is required ({list})"));
        let e = err(call(&s, "power", json!({"action": "reboot"})));
        assert_eq!(e, format!("invalid params: action must be one of {list}"));
    }

    #[test]
    fn clipboard_open_and_info() {
        let (s, calls, _) = system(false);
        assert_eq!(ok(&s, "clip.get", Value::Null), json!({"text": "hi"}));
        let r = call(&s, "door.clipFormats", json!({})).unwrap();
        assert_eq!(r, json!({"formats": ["Text", "PNG"], "restorable": false}));
        let text = json!({"formats": ["UnicodeText", "Chromium internal source URL"]});
        assert_eq!(clip_formats_of(&text)["restorable"], true);
        let odd = json!({"formats": ["Chromium internal source a\nb"]});
        assert_eq!(clip_formats_of(&odd)["restorable"], false);
        assert_eq!(clip_formats_of(&json!({}))["formats"], json!([]));
        let e = err(call(&s, "clip.set", json!({"text": 5})));
        assert_eq!(e, "invalid params: text must be a string");
        let e = err(call(&s, "sys.open", json!({"target": " \t"})));
        assert_eq!(e, "invalid params: target must not be empty");
        let e = err(call(&s, "sys.open", json!({"target": "a\u{1}b"})));
        let want = "invalid params: target must not contain control characters";
        assert_eq!(e, want);
        let e = err(call(&s, "sys.open", json!({"target": "x".repeat(4097)})));
        let want = "invalid params: target is too long (max 4096 characters)";
        assert_eq!(e, want);
        assert_eq!(ok(&s, "sys.open", json!({"target": " C:\\x "})), true);
        let sent = calls.lock().unwrap().clone();
        let want = ("open".to_string(), json!({"target": "C:\\x"}));
        assert_eq!(sent.last(), Some(&want));
        assert!(rt().block_on(s.call("sys.nope", json!({}))).is_none());
    }

    #[test]
    fn system_info() {
        let (s, _, lines) = system(false);
        let r = call(&s, "sys.info", json!({})).unwrap();
        assert_eq!(r["battery"], Value::Null);
        assert_eq!(r["monitors"], json!([{"index": 0}]));
        let load = r["cpuLoad"].as_f64().unwrap();
        assert!((0.0..=100.0).contains(&load));
        assert!(r["cpuCount"].as_u64().unwrap() > 0);
        assert!(r["ips"].is_array());
        let lines = lines.lock().unwrap().clone();
        assert!(ends(&lines, "[system] battery unavailable: no battery"));
    }

    #[test]
    fn javascript_strings_and_collation() {
        assert_eq!(js_string(&json!(1.5)), "1.5");
        assert_eq!(js_string(&json!([1, null, "a"])), "1,,a");
        assert_eq!(js_string(&json!({})), "[object Object]");
        let p = |name: &str, pid: i64| Proc::from_helper(&json!({"name": name, "pid": pid}));
        let mut list = vec![p("b", 1), p("_x", 2), p("B", 0), p("10", 3), p("a", 4)];
        list.sort_by(by_name);
        let names: Vec<&str> = list.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, ["_x", "10", "a", "B", "b"]);
    }
}
