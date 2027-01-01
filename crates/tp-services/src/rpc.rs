//! The method table: one call from the engine (or the host) to its handler, then the caller
//! joins the workspace's room (`pty.*` calls never do).

use std::sync::Arc;

use serde_json::{Map, Value};

use crate::error::{SvcError, SvcResult};
use crate::params::{opt_bool, req_str};
use crate::svccore::{touch_recent, Caller, Core};
use crate::util::lock;
use crate::workspace::valid_ws;
use crate::{
    buffer, focus, git, github, gitlog, gitnet, gitnew, search, state, sync, synclive, watch,
    workspace,
};

/// Methods after which the caller does not join the room (`sync.export`: the caller is another
/// PC and names no workspace; `workspace.focus`: the focus is not presence, the caller opens the
/// folder for its events).
const NO_JOIN: [&str; 6] = [
    "workspace.close",
    "workspace.forget",
    "workspace.resolve",
    "workspace.focus",
    "workspace.focused",
    "sync.export",
];

/// Runs method `m`. A `p` that is not an object is treated as `{}`.
pub fn dispatch(core: &Arc<Core>, m: &str, p: &Value, caller: &Caller) -> SvcResult {
    let empty = Value::Object(Map::new());
    let mut params = p;
    if !p.is_object() {
        params = &empty;
    }
    let result = call(core, m, params, caller);
    match &result {
        Ok(value) => after_success(core, m, params, value, caller),
        Err(e) => log_failure(core, m, e, caller),
    }
    result
}

fn call(core: &Arc<Core>, m: &str, p: &Value, caller: &Caller) -> SvcResult {
    match m {
        "workspace.open" => workspace::open(core, p, caller),
        "workspace.info" => workspace::info(core, p, caller),
        "workspace.close" => workspace::close(core, p, caller),
        "workspace.recent" => workspace::recent(core, p, caller),
        "workspace.forget" => workspace::forget(core, p, caller),
        "workspace.resolve" => workspace::resolve(core, p, caller),
        "workspace.focus" => focus::focus(core, p, caller),
        "workspace.focused" => focus::focused(core, p, caller),
        "fs.roots" => crate::fs::roots(core, p, caller),
        "fs.list" if browse_mode(p) => crate::fs::list_dirs_browse(req_str(p, "path")?),
        "fs.list" => crate::fs::list(core, p, caller),
        "fs.read" => crate::fs::read(core, p, caller),
        "fs.blob" => crate::fs::blob(core, p, caller),
        "fs.write" => crate::fs::write(core, p, caller),
        "fs.stat" => crate::fs::stat(core, p, caller),
        "fs.mkdir" => crate::fs::mkdir(core, p, caller),
        "fs.rename" => crate::fs::rename(core, p, caller),
        "fs.delete" => crate::fs::delete(core, p, caller),
        "fs.search" => search::search(core, p, caller),
        "fs.watch" => watch::fs_watch(core, p, caller),
        "git.status" => git::status(core, p, caller),
        "git.show" => git::show(core, p, caller),
        "git.blob" => git::blob(core, p, caller),
        "git.stage" => git::stage(core, p, caller),
        "git.unstage" => git::unstage(core, p, caller),
        "git.discard" => git::discard(core, p, caller),
        "git.commit" => git::commit(core, p, caller),
        "git.init" => git::init(core, p, caller),
        "git.worktrees" => git::worktrees(core, p, caller),
        "git.log" => gitlog::log(core, p, caller),
        "git.refs" => gitlog::refs(core, p, caller),
        "git.commitChanges" => gitlog::commit_changes(core, p, caller),
        "git.fetch" => gitnet::fetch(core, p, caller),
        "git.pull" => gitnet::pull(core, p, caller),
        "git.push" => gitnet::push(core, p, caller),
        "git.sync" => gitnet::sync(core, p, caller),
        "git.createRepo" => gitnew::create_repo(core, p, caller),
        "git.clone" => crate::gitclone::clone(core, p, caller),
        "git.setIdentity" => gitnew::set_identity(core, p, caller),
        "git.github.status" => github::status(core, p, caller),
        "git.github.setToken" => github::set_token(core, p, caller),
        "git.github.clearToken" => github::clear_token(core, p, caller),
        "git.github.publish" => github::publish(core, p, caller),
        "state.get" => state::get(core, p, caller),
        "state.patch" => state::patch(core, p, caller),
        "buffer.put" => buffer::put(core, p, caller),
        "buffer.list" => buffer::list(core, p, caller),
        "buffer.get" => buffer::get(core, p, caller),
        "buffer.drop" => buffer::drop_buffer(core, p, caller),
        "sync.status" => sync::status(core, p, caller),
        "sync.upload" => sync::upload(core, p, caller),
        "sync.retract" => sync::retract(core, p, caller),
        "sync.preview" => sync::preview(core, p, caller),
        "sync.apply" => sync::apply(core, p, caller),
        "sync.undo" => sync::undo(core, p, caller),
        "sync.dismiss" => sync::dismiss(core, p, caller),
        "sync.export" => synclive::export(core, p, caller),
        "sync.import" => synclive::import(core, p, caller),
        "sync.link" => crate::syncauto::link(core, p, caller),
        "sync.links" => crate::syncauto::links(core, p, caller),
        "sync.auto" => crate::syncauto::auto_now(core, p, caller),
        "sync.hold" => crate::syncauto::hold(core, p, caller),
        "sync.mirror.get" => crate::syncmirror::get(core, p, caller),
        "sync.mirror.set" => crate::syncmirror::set(core, p, caller),
        "sync.shelf.list" => crate::syncshelf::list(core, p),
        "sync.shelf.get" => crate::syncshelf::get(core, p),
        "sync.shelf.set" => crate::syncshelf::set(core, p),
        "sync.web.get" => crate::syncweb::get(core, p),
        "sync.web.set" => crate::syncweb::set(core, p),
        "sync.web.flush" => crate::syncweb::flush_call(core, p),
        "sync.web.proof" => crate::syncweb::proof(core, p, caller),
        // handoff: S begin
        "sync.handoff.get" => crate::syncpub::get(core, p, caller),
        "sync.handoff.set" => crate::syncpub::set(core, p, caller),
        "sync.handoff.flush" => crate::syncpub::flush_call(core, p, caller),
        "sync.handoff.map" => crate::syncpub::map(core, p, caller),
        "sync.handoff.away" => crate::syncpub::away(core, p, caller),
        "sync.handoff.prompt" => crate::syncpub::prompt(core, p, caller),
        "sync.handoff.fix" => crate::syncpub::fix(core, p, caller),
        // handoff: S end
        // handoff: T begin
        "sync.shelf.status" => Ok(crate::syncshelf::status(core)),
        "sync.handoff.continue" => crate::synchandoff::continue_call(core, p, caller),
        "sync.handoff.takeBack" => crate::synchandoff::take_back(core, p, caller),
        "sync.handoff.leases" => crate::synchandoff::leases(core, p, caller),
        "sync.handoff.ask" => crate::synchandoff::ask(core, p, caller),
        "sync.handoff.handOver" => crate::synchandoff::hand_over(core, p, caller),
        // handoff: T end
        _ if m.starts_with("pty.") => crate::ptyrpc::call(core, m, p, caller),
        _ => Err(SvcError::new("E_NOMETHOD", format!("unknown method: {m}"))),
    }
}

/// `fs.list` without `ws` and with `dirsOnly:true`: the folder browser of Open Folder.
fn browse_mode(p: &Value) -> bool {
    p.get("ws").is_none_or(Value::is_null) && opt_bool(p, "dirsOnly", false)
}

/// The caller joins the room of the call's `ws` (`workspace.open`: the returned one).
fn after_success(core: &Arc<Core>, m: &str, p: &Value, result: &Value, caller: &Caller) {
    if caller.client.is_empty() || NO_JOIN.contains(&m) || m.starts_with("pty.") {
        return;
    }
    let mut source = p;
    if m == "workspace.open" {
        source = result;
    }
    let Some(ws) = source.get("ws").and_then(Value::as_str) else {
        return;
    };
    join_room(core, ws, caller);
}

/// Joins the room; a new member is a presence change, the first one starts the watcher.
fn join_room(core: &Arc<Core>, ws: &str, caller: &Caller) {
    if !valid_ws(ws) {
        return;
    }
    let joined = lock(&core.rooms).join(ws, caller);
    if joined.added {
        touch_recent(core);
    }
    if !joined.first {
        return;
    }
    // An open window is a source of the handoff discovery (2.4, C3).
    crate::syncpub::kick(core);
    let Ok(w) = core.workspace_by_id(ws) else {
        return;
    };
    watch::ensure_started(core, &w);
}

/// OS errors are logged (the others are the caller's business).
fn log_failure(core: &Core, m: &str, e: &SvcError, caller: &Caller) {
    if e.code != "E_IO" {
        return;
    }
    let mut from = caller.via.as_str();
    if caller.local {
        from = "this PC";
    }
    core.log(&format!("{m} failed (from {from}): {}", e.message));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::test_core;
    use serde_json::json;

    #[test]
    fn unknown_methods_and_rooms() {
        let (core, base) = test_core("rpc-basic");
        let me = Caller::test(1, "c1");
        let e = dispatch(&core, "nope.nope", &json!({}), &me);
        let e = e.err().unwrap();
        assert_eq!(e.code, "E_NOMETHOD");
        assert_eq!(e.message, "unknown method: nope.nope");
        let dir = base.join("proj");
        std::fs::create_dir_all(&dir).unwrap();
        let p = json!({"path": crate::util::display(&dir)});
        let info = dispatch(&core, "workspace.open", &p, &me).unwrap();
        let ws = info["ws"].as_str().unwrap().to_string();
        assert_eq!(core.room_size(&ws), 1);
        let other = Caller::test(1, "c2");
        let p = json!({"ws": ws});
        dispatch(&core, "workspace.resolve", &p, &other).unwrap();
        assert_eq!(core.room_size(&ws), 1);
        dispatch(&core, "state.get", &p, &other).unwrap();
        assert_eq!(core.room_size(&ws), 2);
        dispatch(&core, "workspace.close", &p, &me).unwrap();
        assert_eq!(core.room_size(&ws), 1);
        let host = Caller::test(0, "");
        dispatch(&core, "state.get", &p, &host).unwrap();
        assert_eq!(core.room_size(&ws), 1);
        let text = json!("text");
        let bad = dispatch(&core, "state.get", &text, &me).err().unwrap();
        assert_eq!(bad.code, "E_BADPARAM");
        // A terminal call names a workspace but never joins its room.
        let assign = json!({"id": "p1", "ws": ws});
        let e = dispatch(&core, "pty.assign", &assign, &other);
        let e = e.err().unwrap();
        assert_eq!(e.message, "unknown terminal: p1");
        dispatch(&core, "pty.list", &p, &other).unwrap();
        assert_eq!(core.room_size(&ws), 1);
        crate::watch::stop(&core.workspace_by_id(&ws).unwrap());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn the_focus_joins_no_room() {
        let (core, base) = test_core("rpc-focus");
        let dir = base.join("proj");
        std::fs::create_dir_all(&dir).unwrap();
        let info = crate::workspace::open_folder(&core, &dir).unwrap();
        let ws = info["ws"].as_str().unwrap().to_string();
        let me = Caller::test(1, "c1");
        let p = json!({"ws": ws});
        let got = dispatch(&core, "workspace.focus", &p, &me).unwrap();
        assert_eq!(got["ws"], ws.as_str());
        assert_eq!(got["rev"], 1);
        let now = dispatch(&core, "workspace.focused", &p, &me).unwrap();
        assert_eq!(now, got);
        assert_eq!(core.room_size(&ws), 0);
        let _ = std::fs::remove_dir_all(&base);
    }
}
