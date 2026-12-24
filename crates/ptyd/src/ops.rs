//! Requests on the terminal-host pipe: every v1 op exactly as `ptycore.js`/`ptyhost.js` answer
//! it (§3.1), and the v2 ops of §3.4 on connections that negotiated `protocol: 2`.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;
use tp_ipc::proto;

use crate::registry::{self, Ctx, SpawnReq};
use crate::server::Conn;
use crate::session::{js, AttachReq};
use crate::shell::{self, ArgsSpec, EnvSpec, Profile};

/// `MAX_INPUT_CHARS` of ptycore.js, in UTF-16 units.
const MAX_INPUT_CHARS: usize = 1024 * 1024;
const DEFAULT_COLS: u16 = 120;
const DEFAULT_ROWS: u16 = 30;
/// `sub`/`snapshot` `lines`: clamped to this range, default the maximum.
const LINES_MIN: i64 = 100;
const LINES_MAX: i64 = 3000;
/// `envAdd` entries kept.
const ENV_ADD_MAX: usize = 32;
const FEATURES: &str = r#"["seq","snapshot","dormant","claude","procs","adopt","ptyTitle"]"#;

/// `{"t":"res","id":X,"ok":true,"r":R}` (`r` is JSON text).
pub(crate) fn res_ok(id: &Value, r: &str) -> String {
    format!(
        "{{\"t\":\"res\",\"id\":{},\"ok\":true,\"r\":{r}}}",
        serde_json::to_string(id).unwrap_or_else(|_| "null".to_string())
    )
}

/// `{"t":"res","id":X,"ok":false,"e":"<msg>"}`.
pub(crate) fn res_err(id: &Value, e: &str) -> String {
    format!(
        "{{\"t\":\"res\",\"id\":{},\"ok\":false,\"e\":{}}}",
        serde_json::to_string(id).unwrap_or_else(|_| "null".to_string()),
        js(e)
    )
}

/// `ready` (§3.1-2, §3.2): the v1 keys in v1 order, then `host` on v2.
pub(crate) fn ready_line(ctx: &Ctx, v2: bool) -> String {
    let mut line = format!(
        "{{\"t\":\"ready\",\"pid\":{},\"version\":{},\"protocol\":{},\"startedAt\":{},\"sessions\":{},\"nextId\":{}",
        std::process::id(),
        js(&ctx.opts.version),
        if v2 { 2 } else { 1 },
        ctx.started_at,
        registry::sessions_json(ctx, v2),
        ctx.reg.next_value()
    );
    if v2 {
        line.push_str(",\"host\":");
        line.push_str(&host_json(ctx));
    }
    line.push('}');
    line
}

/// `ready.host`.
fn host_json(ctx: &Ctx) -> String {
    let draining = crate::adopt::draining();
    format!(
        "{{\"kind\":\"ptyd\",\"bootId\":{},\"primary\":{},\"draining\":{draining},\"upstreams\":{},\"legacy\":{},\"features\":{FEATURES}}}",
        js(&ctx.boot_id),
        !draining,
        crate::adopt::upstreams_json(ctx),
        crate::legacy::status_json(ctx)
    )
}

fn status_json(ctx: &Ctx, v2: bool) -> String {
    let (sessions, live, dormant, poisoned) = ctx.reg.counts();
    let mut out = format!(
        "{{\"pid\":{},\"startedAt\":{},\"version\":{},\"protocol\":{},\"sessions\":{sessions},\"live\":{live},\"clients\":{}",
        std::process::id(),
        ctx.started_at,
        js(&ctx.opts.version),
        if v2 { 2 } else { 1 },
        ctx.hub.count()
    );
    if v2 {
        let draining = crate::adopt::draining();
        out.push_str(&format!(
            ",\"primary\":{},\"draining\":{draining},\"dormant\":{dormant},\"upstreams\":{},\"legacy\":{},\"vt\":{{\"poisoned\":{poisoned}}}",
            !draining,
            crate::adopt::upstreams_json(ctx),
            crate::legacy::status_json(ctx)
        ));
    }
    out.push('}');
    out
}

// ------------------------------------------------------------------------------------------------
// Argument coercions (JS semantics)
// ------------------------------------------------------------------------------------------------

/// JS truthiness.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

fn clamp_u16(v: Option<&Value>, min: i64, max: i64) -> Option<u16> {
    shell::clamp_int(v, min, max).and_then(|n| u16::try_from(n).ok())
}

/// `typeof v === 'string' && v ? v.slice(0, 200) : null`.
fn mirror_of(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| shell::slice_utf16(s, 200))
}

fn env_pairs(v: Option<&Value>, max: usize) -> Vec<(String, String)> {
    let Some(Value::Object(map)) = v else {
        return Vec::new();
    };
    map.iter()
        .take(max)
        .map(|(k, v)| (k.clone(), shell::js_string(Some(v))))
        .collect()
}

fn spawn_req(a: &Value, v2: bool) -> SpawnReq {
    let profile = match a.get("profile").and_then(Value::as_str) {
        Some("claude") if v2 => Profile::Claude,
        _ => Profile::Shell,
    };
    let shell = a
        .get("shell")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && profile == Profile::Shell)
        .map(str::to_string);
    let cwd = if truthy(a.get("cwd")) {
        shell::js_string(a.get("cwd"))
    } else {
        crate::cwd::home_dir().to_string_lossy().into_owned()
    };
    let env = if v2 {
        EnvSpec::Fresh(env_pairs(a.get("envAdd"), ENV_ADD_MAX))
    } else if matches!(a.get("env"), Some(Value::Object(_))) {
        EnvSpec::Given(env_pairs(a.get("env"), usize::MAX))
    } else {
        EnvSpec::Fresh(Vec::new())
    };
    SpawnReq {
        shell,
        args: if profile == Profile::Claude {
            ArgsSpec::Default
        } else {
            ArgsSpec::from_value(a.get("args"))
        },
        cwd,
        cols: clamp_u16(a.get("cols"), 2, 1000).unwrap_or(DEFAULT_COLS),
        rows: clamp_u16(a.get("rows"), 1, 500).unwrap_or(DEFAULT_ROWS),
        title: shell::clean_title(a.get("title")),
        user_title: v2 && a.get("userTitle") == Some(&Value::Bool(true)),
        env,
        profile,
        integration: a.get("shellIntegration") != Some(&Value::Bool(false)),
        mirror_window_id: mirror_of(a.get("mirrorWindowId")),
    }
}

fn json_of<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "null".to_string())
}

/// `procs` result.
#[derive(Serialize)]
struct ProcsR {
    busy: bool,
    programs: Vec<String>,
    claude: Option<ProcsClaude>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProcsClaude {
    running: bool,
    session_id: Option<String>,
}

// ------------------------------------------------------------------------------------------------
// Dispatch
// ------------------------------------------------------------------------------------------------

/// What an op produced.
enum Done {
    /// The JSON text of `r`.
    R(String),
    /// The op queued its reply itself (attach-shaped replies, I2).
    Sent,
}

type OpResult = Result<Done, String>;

fn ok_true() -> OpResult {
    Ok(Done::R("true".to_string()))
}

/// Handles one request line. Replies only when `id` is not null/undefined.
pub(crate) async fn dispatch(ctx: &Arc<Ctx>, conn: &Arc<Conn>, msg: Value) {
    let id = msg.get("id").filter(|v| !v.is_null()).cloned();
    let op = match msg.get("op") {
        Some(Value::String(s)) => s.clone(),
        other => shell::js_string(other),
    };
    let v2 = conn.v2;
    let result: OpResult = match op.as_str() {
        "list" => Ok(Done::R(format!(
            "{{\"sessions\":{},\"nextId\":{}}}",
            registry::sessions_json(ctx, v2),
            ctx.reg.next_value()
        ))),
        "status" => Ok(Done::R(status_json(ctx, v2))),
        "input" => op_input(ctx, &msg),
        "resize" => op_resize(ctx, &msg),
        "meta" => op_meta(ctx, v2, &msg),
        "spawn" | "restore" if !(op == "restore" && !v2) => {
            // I1/I6: the reply precedes every event of the new process on this connection.
            conn.pause();
            let r = blocking(ctx, conn, &op, msg).await;
            reply(ctx, conn, id.as_ref(), &op, r, true);
            conn.resume();
            return;
        }
        "shutdown" => {
            let keep = msg.get("keepStore") == Some(&Value::Bool(true));
            let if_idle = msg.get("ifIdle") == Some(&Value::Bool(true));
            if if_idle {
                let (_, live, _, _) = ctx.reg.counts();
                if live > 0 || ctx.hub.count() > 1 {
                    reply(
                        ctx,
                        conn,
                        id.as_ref(),
                        &op,
                        Err("pty host is busy".into()),
                        false,
                    );
                    return;
                }
            }
            reply(ctx, conn, id.as_ref(), &op, ok_true(), false);
            // The quit is requested by the blocking task itself: this future runs on the
            // connection's reader task, which is aborted when a write to a client that already
            // closed fails (an `exit` of a killed session), and the host must still go.
            let ctx2 = Arc::clone(ctx);
            let ended = tokio::task::spawn_blocking(move || {
                ctx2.reg.shutdown_all(&ctx2, !keep);
                ctx2.request_quit("shutdown requested");
            })
            .await;
            if ended.is_err() {
                ctx.request_quit("shutdown requested");
            }
            return;
        }
        "unsub" if v2 => {
            conn.unsubscribe(&shell::js_string(msg.get("sid")));
            ok_true()
        }
        "kill" | "buffer" => blocking(ctx, conn, &op, msg).await,
        "sub" | "snapshot" | "procs" | "policy" | "checkpoint" | "adoptedBy" if v2 => {
            blocking(ctx, conn, &op, msg).await
        }
        _ => Err(format!("unknown op: {op}")),
    };
    reply(ctx, conn, id.as_ref(), &op, result, false);
}

fn reply(ctx: &Ctx, conn: &Conn, id: Option<&Value>, op: &str, r: OpResult, now: bool) {
    let line = match (id, r) {
        (_, Ok(Done::Sent)) => return,
        (Some(id), Ok(Done::R(r))) => res_ok(id, &r),
        (Some(id), Err(e)) => res_err(id, &e),
        (None, Ok(_)) => return,
        (None, Err(e)) => {
            ctx.log.debug(&format!("pty host: {op} failed: {e}"));
            return;
        }
    };
    if now {
        conn.send_now(&line);
    } else {
        conn.send(&line);
    }
}

/// Ops that may block (process start, disk, the conlist helper, upstream calls).
async fn blocking(ctx: &Arc<Ctx>, conn: &Arc<Conn>, op: &str, msg: Value) -> OpResult {
    let (ctx2, conn2, op2) = (Arc::clone(ctx), Arc::clone(conn), op.to_string());
    match tokio::task::spawn_blocking(move || run_blocking(&ctx2, &conn2, &op2, &msg)).await {
        Ok(r) => r,
        Err(e) => Err(format!("{op} failed: {e}")),
    }
}

fn run_blocking(ctx: &Arc<Ctx>, conn: &Arc<Conn>, op: &str, a: &Value) -> OpResult {
    let id = a.get("id").filter(|v| !v.is_null());
    match op {
        "spawn" => {
            let m = ctx.reg.spawn(ctx, spawn_req(a, conn.v2))?;
            if conn.v2 {
                return Ok(Done::R(json_of(&m)));
            }
            // v1: the session's own view (a pid not announced yet is null, §3.1-5). On Windows
            // the reply always says null, as the Node host's: a `pid` event announced already
            // is held behind this reply (the connection is paused).
            let mut m1 = ctx
                .reg
                .find(&m.id)
                .map_or_else(|| proto::meta1_of(&m), |s| s.meta1());
            if cfg!(windows) {
                m1.pid = None;
            }
            Ok(Done::R(json_of(&m1)))
        }
        "restore" => {
            let sess = session(ctx, a)?;
            if let (Some(c), Some(r)) = (
                clamp_u16(a.get("cols"), 2, 1000),
                clamp_u16(a.get("rows"), 1, 500),
            ) {
                sess.resize(ctx, c, r);
            }
            let m = crate::dormant::restore(ctx, &sess.sid)?;
            Ok(Done::R(json_of(&m)))
        }
        "kill" => {
            let sid = shell::js_string(a.get("sid"));
            ctx.reg.kill(ctx, &sid)?;
            ok_true()
        }
        "buffer" => {
            session(ctx, a)?.buffer(ctx, conn, id);
            Ok(Done::Sent)
        }
        "sub" | "snapshot" => {
            let sess = session(ctx, a)?;
            let since = a.get("since").and_then(Value::as_u64);
            let lines = shell::clamp_int(a.get("lines"), LINES_MIN, LINES_MAX).unwrap_or(LINES_MAX);
            let sub = op == "sub";
            let req = AttachReq {
                since: if sub { since } else { None },
                lines: usize::try_from(lines).unwrap_or(3000),
                raw: sub && a.get("raw") == Some(&Value::Bool(true)),
                adopt: sub && a.get("adopt") == Some(&Value::Bool(true)),
                subscribe: sub,
            };
            sess.attach(ctx, conn, id, &req);
            Ok(Done::Sent)
        }
        "procs" => Ok(Done::R(procs_json(ctx, a)?)),
        "policy" => {
            let mut p = crate::dormant::read_policy(&ctx.opts.data);
            match a.get("restoreAfterRestart").and_then(Value::as_str) {
                Some("all") => p.restore_after_restart = crate::dormant::RestoreMode::All,
                Some("ask") => p.restore_after_restart = crate::dormant::RestoreMode::Ask,
                _ => {}
            }
            // `historyOnDisk` absent → true (§3.4).
            p.history_on_disk = a
                .get("historyOnDisk")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            crate::dormant::write_policy(&ctx.opts.data, p)?;
            let on = p.history_on_disk && !ctx.opts.no_history;
            if ctx.store.history() != on {
                ctx.store.set_history(on);
                ctx.reg.kick_gc();
            }
            ok_true()
        }
        "checkpoint" => {
            // Answered once everything is on disk (PROTOCOL.md: it flushes and fsyncs), within the
            // client's 15 s request timeout; an error when the disk is slower than that.
            if ctx
                .reg
                .checkpoint_within(ctx, std::time::Duration::from_secs(10))
            {
                ok_true()
            } else {
                Err("checkpoint: the store did not finish in 10 s".to_string())
            }
        }
        "adoptedBy" => {
            let pid = a
                .get("pid")
                .and_then(Value::as_u64)
                .and_then(|p| u32::try_from(p).ok())
                .ok_or_else(|| "pid must be a number".to_string())?;
            let version = a.get("version").and_then(Value::as_str).unwrap_or("");
            let released = crate::adopt::on_adopted_by(ctx, pid, version);
            let list = serde_json::to_string(&released).unwrap_or_else(|_| "[]".to_string());
            Ok(Done::R(format!("{{\"released\":{list}}}")))
        }
        other => Err(format!("unknown op: {other}")),
    }
}

/// `get(a.sid)` of ptycore.js.
fn session(ctx: &Ctx, a: &Value) -> Result<Arc<crate::session::Session>, String> {
    let sid = shell::js_string(a.get("sid"));
    ctx.reg
        .find(&sid)
        .ok_or_else(|| format!("no such session: {sid}"))
}

fn op_input(ctx: &Arc<Ctx>, a: &Value) -> OpResult {
    let sess = session(ctx, a)?;
    let Some(d) = a.get("d").and_then(Value::as_str) else {
        return Err("d must be a string".to_string());
    };
    if shell::utf16_len(d) > MAX_INPUT_CHARS {
        return Err("input too large".to_string());
    }
    sess.input(ctx, d)?;
    ok_true()
}

fn op_resize(ctx: &Arc<Ctx>, a: &Value) -> OpResult {
    let sess = session(ctx, a)?;
    let (Some(c), Some(r)) = (
        clamp_u16(a.get("cols"), 2, 1000),
        clamp_u16(a.get("rows"), 1, 500),
    ) else {
        return Err("cols and rows must be numbers".to_string());
    };
    sess.resize(ctx, c, r);
    ok_true()
}

fn op_meta(ctx: &Arc<Ctx>, v2: bool, a: &Value) -> OpResult {
    let sess = session(ctx, a)?;
    let title = shell::clean_title(a.get("title"));
    let mirror = match a.get("mirrorWindowId") {
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) => Some((!s.is_empty()).then(|| shell::slice_utf16(s, 200))),
        _ => None,
    };
    // `resetTitle` (v2 only: the v1 op is exactly the Node host's).
    let reset = v2 && a.get("resetTitle") == Some(&Value::Bool(true));
    sess.set_meta(ctx, title, mirror, reset);
    ok_true()
}

fn procs_json(ctx: &Ctx, a: &Value) -> Result<String, String> {
    let sess = session(ctx, a)?;
    let live = ctx.reg.live().into_iter().find(|l| l.sid == sess.sid);
    let r = match live {
        Some(l) => {
            let (busy, programs) = crate::procs::busy(&l);
            let claude = match (crate::procs::snapshot(), l.pid) {
                (Ok(t), Some(pid)) => crate::claude::detect(&t, pid, &l.session_dir),
                _ => None,
            };
            ProcsR {
                busy: busy || claude.as_ref().is_some_and(|c| c.running),
                programs,
                claude: claude.map(|c| ProcsClaude {
                    running: c.running,
                    session_id: c.session_id,
                }),
            }
        }
        None => ProcsR {
            busy: false,
            programs: Vec::new(),
            claude: None,
        },
    };
    serde_json::to_string(&r).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::Log;
    use crate::registry::{Hooks, SessionMeta};
    use crate::session::{PtyParts, PtyProc, PtyReq};
    use serde_json::json;
    use std::io::Read;
    use std::path::Path;
    use std::time::Duration;

    struct FakeProc;

    impl PtyProc for FakeProc {
        fn pid(&self) -> Option<u32> {
            Some(4242)
        }
        fn resize(&self, _cols: u16, _rows: u16) -> Result<(), String> {
            Ok(())
        }
        fn kill(&self, _exe: &Path) {}
    }

    /// Output "hi" at once, then EOF after 100 ms.
    struct FakeOut(u8);

    impl Read for FakeOut {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.0 += 1;
            if self.0 == 1 {
                buf[..2].copy_from_slice(b"hi");
                return Ok(2);
            }
            std::thread::sleep(Duration::from_millis(100));
            Ok(0)
        }
    }

    /// Program titles: ConPTY's start-up path, a status glyph, then two quick changes.
    struct TitledOut(usize);

    impl Read for TitledOut {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let steps: [(u64, &[u8]); 4] = [
                (0, b"\x1b]0;C:\\Windows\\SYSTEM32\\cmd.exe\x07"),
                (20, b"\x1b]2;\xe2\x9c\xb3 Fix Arabic\x07"),
                (300, b"\x1b]2;one\x07"),
                (50, b"\x1b]2;two\x07"),
            ];
            let Some(&(wait, bytes)) = steps.get(self.0) else {
                std::thread::sleep(Duration::from_millis(2500));
                return Ok(0);
            };
            self.0 += 1;
            std::thread::sleep(Duration::from_millis(wait));
            buf[..bytes.len()].copy_from_slice(bytes);
            Ok(bytes.len())
        }
    }

    fn fake_spawn(req: &PtyReq) -> Result<PtyParts, String> {
        if req.file == "missing" {
            return Err("not found".to_string());
        }
        if req.file == "titled" {
            return Ok(PtyParts {
                proc: Box::new(FakeProc),
                reader: Box::new(TitledOut(0)),
                writer: Box::new(std::io::sink()),
                wait: Box::new(|| {
                    std::thread::sleep(Duration::from_millis(2500));
                    (Some(0), None)
                }),
            });
        }
        Ok(PtyParts {
            proc: Box::new(FakeProc),
            reader: Box::new(FakeOut(0)),
            writer: Box::new(std::io::sink()),
            wait: Box::new(|| {
                std::thread::sleep(Duration::from_millis(200));
                (Some(0), None)
            }),
        })
    }

    fn test_ctx(name: &str) -> (tokio::runtime::Runtime, Arc<Ctx>, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "ptyd-ops-{name}-{}-{}",
            std::process::id(),
            tp_ipc::util::now_ms()
        ));
        std::fs::create_dir_all(root.join("data").join("ptyd")).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        let args: Vec<String> = [
            "--home",
            &*root.join("home").to_string_lossy(),
            "--data",
            &*root.join("data").to_string_lossy(),
            "--no-adopt",
            "--no-legacy",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let opts = crate::opts::parse(&args).unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let ctx = Ctx::new(
            opts,
            Log::none(),
            "w1".to_string(),
            std::env::temp_dir(),
            rt.handle().clone(),
            fake_spawn,
        );
        ctx.store
            .start(Arc::new(Hooks(Arc::downgrade(&ctx))))
            .unwrap();
        (rt, ctx, root)
    }

    fn lines(out: &str) -> Vec<Value> {
        out.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn spawn_reply_precedes_data_and_exit_follows_data() {
        let (rt, ctx, root) = test_ctx("i1");
        let conn = Conn::new(1, false, Log::none());
        ctx.hub.add(Arc::clone(&conn));
        let msg = json!({"id": 1, "op": "spawn", "shell": "fake", "cols": "90"});
        rt.block_on(dispatch(&ctx, &conn, msg));
        std::thread::sleep(Duration::from_millis(800));
        let out = lines(&conn.take_output());
        assert_eq!(out[0]["t"], "res", "{out:?}");
        assert_eq!(out[0]["r"]["id"], "p1");
        assert_eq!(out[0]["r"]["cols"], 90);
        assert_eq!(out[0]["r"]["rows"], 30);
        assert_eq!(out[0]["r"]["title"], "fake");
        let data = out.iter().position(|l| l["ev"] == "data").unwrap();
        let exit = out.iter().position(|l| l["ev"] == "exit").unwrap();
        assert!(data > 0 && exit > data, "{out:?}");
        assert_eq!(out[data]["d"], "hi");
        assert!(out[data].get("seq").is_none(), "v1 data has no seq");
        assert_eq!(out[exit]["exitCode"], 0);
        // A failed start and the exact v1 errors.
        let bad = json!({"id": "x", "op": "spawn", "shell": "missing"});
        rt.block_on(dispatch(&ctx, &conn, bad));
        rt.block_on(dispatch(
            &ctx,
            &conn,
            json!({"id": 2, "op": "input", "sid": "p9", "d": "x"}),
        ));
        rt.block_on(dispatch(
            &ctx,
            &conn,
            json!({"id": 3, "op": "input", "sid": "p1"}),
        ));
        rt.block_on(dispatch(
            &ctx,
            &conn,
            json!({"id": 4, "op": "input", "sid": "p1", "d": "x"}),
        ));
        rt.block_on(dispatch(
            &ctx,
            &conn,
            json!({"id": 5, "op": "resize", "sid": "p1", "cols": "x", "rows": 3}),
        ));
        rt.block_on(dispatch(
            &ctx,
            &conn,
            json!({"id": 6, "op": "sub", "sid": "p1"}),
        ));
        rt.block_on(dispatch(&ctx, &conn, json!({"op": "nope"})));
        let out = lines(&conn.take_output());
        let errs: Vec<&str> = out.iter().filter_map(|l| l["e"].as_str()).collect();
        assert_eq!(
            errs,
            vec![
                "failed to start missing: not found",
                "no such session: p9",
                "d must be a string",
                "session has exited",
                "cols and rows must be numbers",
                "unknown op: sub",
            ]
        );
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn program_titles_never_replace_the_title() {
        let (rt, ctx, root) = test_ctx("titles");
        let conn = Conn::new(1, true, Log::none());
        ctx.hub.add(Arc::clone(&conn));
        let msg = json!({"id": 1, "op": "spawn", "shell": "titled"});
        rt.block_on(dispatch(&ctx, &conn, msg));
        let sess = ctx.reg.find("p1").unwrap();
        // The fake writes its titles 0, 20, 320 and 370 ms after it starts, and a slow runner may
        // take a while to start it: poll for the first program title ("one" is 300 ms later).
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let m = loop {
            let m = sess.meta2();
            if m.program_title.is_some() || std::time::Instant::now() > deadline {
                break m;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        // The shell's path is no program title; the status glyph goes.
        assert_eq!(m.program_title.as_deref(), Some("Fix Arabic"));
        assert_eq!((m.title.as_str(), m.title_set), ("titled", false));
        // Two changes within a second: one trailing event with the latest.
        std::thread::sleep(Duration::from_millis(1500));
        let out = lines(&conn.take_output());
        let shown: Vec<&str> = out
            .iter()
            .filter(|l| l["ev"] == "meta")
            .filter_map(|l| l["session"]["programTitle"].as_str())
            .collect();
        assert_eq!(shown.first(), Some(&"Fix Arabic"), "{out:?}");
        assert_eq!(shown.last(), Some(&"two"), "{out:?}");
        assert!(!shown.contains(&"one"), "{out:?}");
        assert!(out.iter().all(|l| l["session"]["title"] != "Fix Arabic"));
        // A rename wins over the program title; a reset (v2 only) gives the shell name back.
        let rename = json!({"id": 2, "op": "meta", "sid": "p1", "title": "Build"});
        rt.block_on(dispatch(&ctx, &conn, rename));
        let m = sess.meta2();
        assert_eq!((m.title.as_str(), m.title_set), ("Build", true));
        assert_eq!(m.program_title.as_deref(), Some("two"));
        let reset = json!({"id": 3, "op": "meta", "sid": "p1", "resetTitle": true});
        rt.block_on(dispatch(&ctx, &conn, reset));
        let m = sess.meta2();
        assert_eq!((m.title.as_str(), m.title_set), ("titled", false));
        // v1 sees the title alone, never the program title.
        let v1 = serde_json::to_value(sess.meta1()).unwrap();
        assert!(v1.get("programTitle").is_none());
        assert!(v1.get("titleSet").is_none());
        ctx.reg.kill(&ctx, "p1").unwrap();
        // The fake process ends 2.5 s after its start.
        std::thread::sleep(Duration::from_millis(1200));
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn max_exited_prunes_the_oldest_real_exits() {
        let (rt, ctx, root) = test_ctx("prune");
        let conn = Conn::new(1, false, Log::none());
        ctx.hub.add(Arc::clone(&conn));
        for i in 1..=35u64 {
            let m = SessionMeta {
                v: 1,
                uid: format!("{i:032x}"),
                id: format!("p{i}"),
                exited: true,
                exit_code: Some(0),
                end_reason: Some(if i == 1 { "restart" } else { "exit" }.to_string()),
                ended_at: Some(1000 + i),
                ..SessionMeta::default()
            };
            ctx.reg.insert_loaded(m);
        }
        ctx.reg.prune(&ctx);
        let out = lines(&conn.take_output());
        let removed: Vec<&str> = out.iter().filter_map(|l| l["sid"].as_str()).collect();
        // p1 is dormant (restart): never pruned. 34 real exits → the 2 oldest go.
        assert_eq!(removed, vec!["p2", "p3"]);
        assert_eq!(ctx.reg.all().len(), 33);
        assert!(ctx.reg.find("p1").is_some());
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn res_lines() {
        assert_eq!(
            res_ok(&json!(1), "true"),
            r#"{"t":"res","id":1,"ok":true,"r":true}"#
        );
        assert_eq!(
            res_err(&json!("a"), "no such session: p1"),
            r#"{"t":"res","id":"a","ok":false,"e":"no such session: p1"}"#
        );
        assert!(!truthy(Some(&json!(0))));
        assert!(!truthy(Some(&json!(""))));
        assert!(truthy(Some(&json!("C:\\"))));
        let r = spawn_req(
            &json!({"shell": "", "args": "-l", "cwd": 0, "rows": 9999, "mirrorWindowId": ""}),
            false,
        );
        assert_eq!(r.shell, None);
        assert_eq!(r.args, ArgsSpec::Line("-l".to_string()));
        assert_eq!(r.rows, 500);
        assert_eq!(r.cols, 120);
        assert_eq!(r.mirror_window_id, None);
        let r = spawn_req(
            &json!({"profile": "claude", "shell": "bash", "env": {"A": "1"}}),
            true,
        );
        assert_eq!(r.profile, Profile::Claude);
        assert_eq!(r.shell, None);
        assert!(matches!(r.env, EnvSpec::Fresh(ref v) if v.is_empty()));
    }
}
