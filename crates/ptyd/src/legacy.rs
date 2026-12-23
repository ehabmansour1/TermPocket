//! The legacy face (spec §6.6, D11): the primary ptyd also listens on the pipe name old clients
//! compute (`node_legacy_pipe(config)`) and writes `<config>/ptyhost.json` in the Node format, so
//! "Revert to previous agent" and older apps see every terminal (v1).
//!
//! It is held only while ptyd is primary (not draining) and no live Node host owns
//! `ptyhost.json` (the `assertInfoFileFree` rule); a stale file is replaced. The file is removed on
//! exit or on `adoptedBy`, only if its secret is still ours.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{json, Value};
use tp_ipc::{auth, info, names, util};

use crate::registry::Ctx;

/// How often the face re-checks whether it may (or must stop to) hold the name.
const CHECK: Duration = Duration::from_secs(2);
/// After a failed bind (the name is in use), the next attempt waits this long.
const BIND_RETRY_MS: u64 = 60_000;
/// The protocol written to `ptyhost.json` (the face speaks v1).
const LEGACY_PROTOCOL: u8 = 1;

struct Face {
    task: tokio::task::JoinHandle<()>,
    secret: String,
    file: PathBuf,
}

static FACE: Mutex<Option<Face>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn info_file(ctx: &Ctx) -> PathBuf {
    ctx.opts.home.join("ptyhost.json")
}

/// The name old clients compute for this config folder.
fn legacy_pipe(ctx: &Ctx) -> String {
    names::node_legacy_pipe(&ctx.opts.home.to_string_lossy())
}

/// `ready.host.legacy` / `status.legacy`: `{pipe, on}`.
pub(crate) fn status_json(ctx: &Ctx) -> Value {
    json!({"pipe": legacy_pipe(ctx), "on": lock(&FACE).is_some()})
}

/// May ptyd write `ptyhost.json` (the EOWNED rule)? Not while another live process owns it,
/// whatever pipe it names; a missing file, our own, or a stale one (dead pid) may be replaced.
fn may_take(current: Option<(u32, bool)>, own_pid: u32) -> bool {
    match current {
        None => true,
        Some((pid, alive)) => pid == own_pid || !alive,
    }
}

fn current_owner(file: &Path) -> Option<(u32, bool)> {
    let li = info::read_legacy(file)?;
    Some((li.pid, util::pid_alive(li.pid)))
}

/// Hold the legacy face while allowed: checks every 2 s, binds at most once a minute after a
/// failure, and lets go when ptyd drains or a live host takes `ptyhost.json`.
pub(crate) fn start(ctx: &Arc<Ctx>) {
    if ctx.opts.no_legacy {
        return;
    }
    let ctx2 = Arc::clone(ctx);
    ctx.rt.spawn(async move {
        let mut last_fail: Option<u64> = None;
        loop {
            step(&ctx2, &mut last_fail);
            tokio::time::sleep(CHECK).await;
        }
    });
}

fn step(ctx: &Arc<Ctx>, last_fail: &mut Option<u64>) {
    let file = info_file(ctx);
    let own = std::process::id();
    let held_secret = lock(&FACE).as_ref().map(|f| f.secret.clone());
    if let Some(secret) = held_secret {
        let still_ours = info::read_legacy(&file).is_some_and(|li| li.secret == secret);
        if crate::adopt::draining() || !still_ours {
            ctx.log.info("legacy: releasing the legacy face");
            release(ctx);
        }
        return;
    }
    if crate::adopt::draining() || !may_take(current_owner(&file), own) {
        return;
    }
    let now = util::now_ms();
    if last_fail.is_some_and(|t| now.saturating_sub(t) < BIND_RETRY_MS) {
        return;
    }
    let pipe = legacy_pipe(ctx);
    match take(ctx, &pipe, &file) {
        Ok(()) => {
            *last_fail = None;
            ctx.log
                .info(&format!("legacy: serving old clients on {pipe}"));
        }
        Err(e) => {
            if last_fail.is_none() {
                ctx.log.warn(&format!(
                    "legacy: cannot hold {pipe}: {e}; retrying every minute"
                ));
            }
            *last_fail = Some(now);
        }
    }
}

/// Bind the computed name, write `ptyhost.json` (its own secret), re-read it (another host may
/// have won the race, R14), then serve v1 on it.
fn take(ctx: &Arc<Ctx>, pipe: &str, file: &Path) -> Result<(), String> {
    let listener = tp_ipc::pipe::bind(pipe)?;
    let secret = auth::new_secret()?;
    let li = info::LegacyInfo {
        pid: std::process::id(),
        pipe: pipe.to_string(),
        secret: secret.clone(),
        started_at: util::now_ms(),
        version: ctx.opts.version.clone(),
        protocol: LEGACY_PROTOCOL,
    };
    info::write_legacy(file, &li)?;
    if !info::read_legacy(file).is_some_and(|cur| cur.secret == secret) {
        return Err("ptyhost.json was taken by another host".into());
    }
    let task = ctx.rt.spawn(crate::server::accept_loop(
        Arc::clone(ctx),
        listener,
        secret.clone(),
    ));
    *lock(&FACE) = Some(Face {
        task,
        secret,
        file: file.to_path_buf(),
    });
    Ok(())
}

/// Stop listening on the legacy name and remove `ptyhost.json` if its secret is still ours (on
/// exit and on `adoptedBy`). Connections already open keep being served.
pub(crate) fn release(ctx: &Arc<Ctx>) {
    let face = lock(&FACE).take();
    if let Some(f) = face {
        f.task.abort();
        info::remove_if_secret(&f.file, &f.secret);
        ctx.log.info("legacy: legacy face released");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eowned_rule() {
        let own = 100;
        assert!(may_take(None, own), "no file");
        assert!(may_take(Some((own, true)), own), "our own file");
        assert!(
            !may_take(Some((200, true)), own),
            "a live foreign host (another pipe) → refuse"
        );
        assert!(may_take(Some((200, false)), own), "stale file → replaced");
    }

    #[test]
    fn stale_file_is_detected() {
        let d = std::env::temp_dir().join(format!("tp-ptyd-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let file = d.join("ptyhost.json");
        assert_eq!(current_owner(&file), None);
        let stale = r#"{"pid": 2147483646, "pipe": "\\\\.\\pipe\\x", "secret": "s", "startedAt": 1, "version": "1.0.0", "protocol": 1}"#;
        std::fs::write(&file, stale).unwrap();
        let owner = current_owner(&file);
        assert_eq!(owner, Some((2_147_483_646, false)));
        assert!(may_take(owner, std::process::id()));
        let live = format!(
            r#"{{"pid": {}, "pipe": "p", "secret": "s", "startedAt": 1, "version": "1.0.0", "protocol": 1}}"#,
            std::process::id()
        );
        std::fs::write(&file, live).unwrap();
        assert!(may_take(current_owner(&file), std::process::id()));
        assert!(!may_take(current_owner(&file), std::process::id() + 1));
        let _ = std::fs::remove_dir_all(&d);
    }
}
