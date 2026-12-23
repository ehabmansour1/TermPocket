//! Which terminal belongs to which workspace, persisted in `<data>/workspaces/ptyws.json`.
//!
//! The terminal sessions (ptysess.rs) link a terminal when it is created with `ws` (or moved),
//! unlink it when it ends for good, and reconcile the links with the terminal host's list after
//! every change, so the links are the live and dormant terminals (a dormant one comes back after
//! a reboot, in its folder). A link carries the session's `createdAt`: it is trusted only when
//! that matches, so an id reused by a new terminal host never inherits an old workspace.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use serde_json::{json, Map, Value};

use crate::util::{atomic_write, display, json_bytes, load_json};
use crate::workspace::valid_ws;

/// At most this many links are kept (the oldest go first).
const MAX_LINKS: usize = 2000;

/// pty id → (ws, createdAt).
type LinkMap = BTreeMap<String, (String, u64)>;

pub struct PtyLinks {
    links: LinkMap,
    /// Terminals that rang the bell since their last input (memory only).
    attention: HashSet<String>,
    /// Terminals that ended with a reboot and wait to be restarted (memory only).
    dormant: HashSet<String>,
    file: PathBuf,
}

/// One terminal of the host's list, for [`PtyLinks::retain_live`].
pub struct LiveKey {
    pub id: String,
    pub created_at: u64,
    pub exited: bool,
    pub dormant: bool,
}

impl PtyLinks {
    /// Loads `file`; the second value is a line to log when it was corrupt (it starts empty).
    pub fn load(file: PathBuf) -> (PtyLinks, Option<String>) {
        let mut links = LinkMap::new();
        let mut warning = None;
        match load_json(&file) {
            Ok(Some(v)) => parse_links(&v, &mut links),
            Ok(None) => {}
            Err(line) => warning = Some(line),
        }
        let loaded = PtyLinks {
            links,
            attention: HashSet::new(),
            dormant: HashSet::new(),
            file,
        };
        (loaded, warning)
    }

    /// Links a terminal to `ws`; `Ok(true)` when the links changed (an error means they changed
    /// in memory but could not be saved).
    pub fn link(&mut self, id: &str, ws: &str, created_at: u64) -> Result<bool, String> {
        let entry = (ws.to_string(), created_at);
        if self.links.get(id) == Some(&entry) {
            return Ok(false);
        }
        self.links.insert(id.to_string(), entry);
        self.prune();
        self.save()?;
        Ok(true)
    }

    /// Unlinks a terminal; `Ok(true)` when it was linked.
    pub fn unlink(&mut self, id: &str) -> Result<bool, String> {
        if self.links.remove(id).is_none() {
            return Ok(false);
        }
        self.save()?;
        Ok(true)
    }

    /// The workspace of terminal `id` when its link carries `created_at`.
    pub fn ws_of(&self, id: &str, created_at: u64) -> Option<String> {
        let (ws, at) = self.links.get(id)?;
        (*at == created_at).then(|| ws.clone())
    }

    /// Reconciles with the host's list: drops every link whose `(id, createdAt)` is not a live or
    /// dormant terminal of `sessions` (`!exited || dormant`); `Ok(true)` when one was dropped.
    pub fn retain_live(&mut self, sessions: &[LiveKey]) -> Result<bool, String> {
        let kept = sessions.iter().filter(|s| !s.exited || s.dormant);
        let keep: HashSet<(&str, u64)> = kept.map(|s| (s.id.as_str(), s.created_at)).collect();
        let mut stale = Vec::new();
        for (id, (_, at)) in &self.links {
            if !keep.contains(&(id.as_str(), *at)) {
                stale.push(id.clone());
            }
        }
        if stale.is_empty() {
            return Ok(false);
        }
        for id in &stale {
            self.links.remove(id);
        }
        self.save()?;
        Ok(true)
    }

    /// The complete set of terminals that rang the bell. True when it differs from the previous
    /// one.
    pub fn set_attention(&mut self, ids: Vec<String>) -> bool {
        let next: HashSet<String> = ids.into_iter().collect();
        if next == self.attention {
            return false;
        }
        self.attention = next;
        true
    }

    /// The complete set of dormant terminals. True when it differs from the previous one.
    pub fn set_dormant(&mut self, ids: Vec<String>) -> bool {
        let next: HashSet<String> = ids.into_iter().collect();
        if next == self.dormant {
            return false;
        }
        self.dormant = next;
        true
    }

    /// The number of live terminals linked to `ws` that need attention.
    pub fn attention_count(&self, ws: &str) -> usize {
        let mut count = 0;
        for (id, (w, _)) in &self.links {
            if w == ws && self.attention.contains(id) {
                count += 1;
            }
        }
        count
    }

    /// The number of dormant terminals linked to `ws`.
    pub fn dormant_count(&self, ws: &str) -> usize {
        let mut count = 0;
        for (id, (w, _)) in &self.links {
            if w == ws && self.dormant.contains(id) {
                count += 1;
            }
        }
        count
    }

    /// `{"p3": {"ws": …, "createdAt": …}}` (the content of the file).
    pub fn snapshot(&self) -> Value {
        let mut map = Map::new();
        for (id, (ws, at)) in &self.links {
            map.insert(id.clone(), json!({"ws": ws, "createdAt": at}));
        }
        Value::Object(map)
    }

    /// The number of running terminals linked to `ws` (a dormant one is not running).
    pub fn live_count(&self, ws: &str) -> usize {
        let mut count = 0;
        for (id, (w, _)) in &self.links {
            if w == ws && !self.dormant.contains(id) {
                count += 1;
            }
        }
        count
    }

    fn prune(&mut self) {
        let excess = self.links.len().saturating_sub(MAX_LINKS);
        if excess == 0 {
            return;
        }
        let mut by_age: Vec<(u64, String)> = Vec::new();
        for (id, (_, at)) in &self.links {
            by_age.push((*at, id.clone()));
        }
        by_age.sort();
        for (_, id) in by_age.into_iter().take(excess) {
            self.links.remove(&id);
        }
    }

    fn save(&self) -> Result<(), String> {
        let doc = json!({"v": 1, "links": self.snapshot()});
        if let Err(e) = atomic_write(&self.file, &json_bytes(&doc)) {
            return Err(format!("could not save {}: {e}", display(&self.file)));
        }
        Ok(())
    }
}

fn parse_links(v: &Value, links: &mut LinkMap) {
    let Some(map) = v.get("links").and_then(Value::as_object) else {
        return;
    };
    for (id, entry) in map {
        let ws = entry.get("ws").and_then(Value::as_str).unwrap_or_default();
        let Some(at) = entry.get("createdAt").and_then(Value::as_u64) else {
            continue;
        };
        if valid_pty_id(id) && valid_ws(ws) {
            links.insert(id.clone(), (ws.to_string(), at));
        }
    }
}

/// A pty id ("p3"): 1–64 of `[A-Za-z0-9_-]`.
pub fn valid_pty_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(crate::util::is_id_byte)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WS: &str = "0123456789abcdef";

    fn temp_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tp-svc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("ptyws.json")
    }

    fn key(id: &str, created_at: u64, exited: bool, dormant: bool) -> LiveKey {
        LiveKey {
            id: id.to_string(),
            created_at,
            exited,
            dormant,
        }
    }

    #[test]
    fn link_unlink_snapshot_and_reload() {
        let file = temp_file("ptylinks-basic");
        let (mut links, warning) = PtyLinks::load(file.clone());
        assert!(warning.is_none());
        assert!(links.link("p1", WS, 100).unwrap());
        assert!(links.link("p2", WS, 200).unwrap());
        assert!(links.link("p3", "fedcba9876543210", 300).unwrap());
        assert!(!links.link("p3", "fedcba9876543210", 300).unwrap());
        assert_eq!(links.live_count(WS), 2);
        assert!(links.unlink("p2").unwrap());
        assert!(!links.unlink("p-none").unwrap());
        let want = json!({
            "p1": {"ws": WS, "createdAt": 100},
            "p3": {"ws": "fedcba9876543210", "createdAt": 300},
        });
        assert_eq!(links.snapshot(), want);
        let (again, _) = PtyLinks::load(file.clone());
        assert_eq!(again.snapshot(), want);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[test]
    fn retain_live_matches_id_and_created_at() {
        let file = temp_file("ptylinks-live");
        let (mut links, _) = PtyLinks::load(file.clone());
        links.link("p1", WS, 100).unwrap();
        links.link("p2", WS, 200).unwrap();
        links.link("p3", WS, 300).unwrap();
        let live = vec![key("p1", 100, false, false), key("p2", 999, false, false)];
        assert!(links.retain_live(&live).unwrap());
        let want = json!({"p1": {"ws": WS, "createdAt": 100}});
        assert_eq!(links.snapshot(), want);
        assert!(!links.retain_live(&live).unwrap());
        let (again, _) = PtyLinks::load(file.clone());
        assert_eq!(again.live_count(WS), 1);
        assert_eq!(again.ws_of("p1", 100).as_deref(), Some(WS));
        assert_eq!(again.ws_of("p1", 101), None);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[test]
    fn retain_live_keeps_dormant_sessions() {
        let file = temp_file("ptylinks-dormant");
        let (mut links, _) = PtyLinks::load(file.clone());
        links.link("p1", WS, 100).unwrap();
        links.link("p2", WS, 200).unwrap();
        links.link("p3", WS, 300).unwrap();
        // p1 runs, p2 ended with a reboot (exited and dormant), p3 really exited.
        let list = vec![
            key("p1", 100, false, false),
            key("p2", 200, true, true),
            key("p3", 300, true, false),
        ];
        assert!(links.retain_live(&list).unwrap());
        assert_eq!(links.ws_of("p2", 200).as_deref(), Some(WS));
        assert_eq!(links.ws_of("p3", 300), None);
        assert!(links.set_dormant(vec!["p2".to_string()]));
        assert!(!links.set_dormant(vec!["p2".to_string()]));
        assert_eq!(links.live_count(WS), 1);
        assert_eq!(links.dormant_count(WS), 1);
        assert_eq!(links.dormant_count("fedcba9876543210"), 0);
        assert!(links.set_dormant(Vec::new()));
        assert_eq!(links.live_count(WS), 2);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[test]
    fn the_oldest_links_go_beyond_the_cap() {
        let file = temp_file("ptylinks-cap");
        let (mut links, _) = PtyLinks::load(file.clone());
        for i in 0..MAX_LINKS {
            let at = 1000 + i as u64;
            links.links.insert(format!("p{i}"), (WS.to_string(), at));
        }
        links.link("new", WS, 5000).unwrap();
        assert_eq!(links.live_count(WS), MAX_LINKS);
        assert!(!links.links.contains_key("p0"));
        assert!(links.links.contains_key("p1"));
        assert!(links.links.contains_key("new"));
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[test]
    fn attention_counts_linked_terminals_only() {
        let file = temp_file("ptylinks-attention");
        let (mut links, _) = PtyLinks::load(file.clone());
        links.link("p1", WS, 100).unwrap();
        links.link("p2", WS, 200).unwrap();
        links.link("p3", "fedcba9876543210", 300).unwrap();
        assert_eq!(links.attention_count(WS), 0);
        let ids = vec!["p1".to_string(), "p3".to_string(), "p9".to_string()];
        assert!(links.set_attention(ids.clone()));
        assert!(!links.set_attention(ids));
        assert_eq!(links.attention_count(WS), 1);
        assert_eq!(links.attention_count("fedcba9876543210"), 1);
        assert_eq!(links.attention_count("0000000000000000"), 0);
        links.unlink("p1").unwrap();
        assert_eq!(links.attention_count(WS), 0);
        // Memory only: neither the file nor the snapshot carries it.
        let (again, _) = PtyLinks::load(file.clone());
        assert_eq!(again.attention_count("fedcba9876543210"), 0);
        assert!(links.snapshot()["p3"].get("attention").is_none());
        assert!(links.set_attention(Vec::new()));
        assert_eq!(links.attention_count("fedcba9876543210"), 0);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[test]
    fn a_corrupt_file_starts_empty() {
        let file = temp_file("ptylinks-bad");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "{not json").unwrap();
        let (links, warning) = PtyLinks::load(file.clone());
        assert!(warning.is_some());
        assert_eq!(links.snapshot(), json!({}));
        assert!(!file.exists());
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}
