//! Rooms: which `/ws` client (per engine link) has which workspace open. Workspace events go to
//! the members of its room only (`to:[clientId]` per link).

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use crate::svccore::Caller;
use crate::util::now_ms;

/// One client in a room (`workspace.recent` lists them as `openOn`).
#[derive(Clone)]
pub struct Member {
    pub device: String,
    pub via: String,
    pub since: u64,
}

/// (engine link, client id): client ids are only unique within one engine process.
pub type RoomKey = (u64, String);

#[derive(Default)]
pub struct Rooms {
    by_ws: HashMap<String, HashMap<RoomKey, Member>>,
    empty_since: HashMap<String, Instant>,
}

impl Rooms {
    /// Adds the caller to the room of `ws`; true when the room was empty.
    pub fn join(&mut self, ws: &str, caller: &Caller) -> bool {
        let room = self.by_ws.entry(ws.to_string()).or_default();
        let was_empty = room.is_empty();
        let member = Member {
            device: caller.device.clone(),
            via: caller.via.clone(),
            since: now_ms(),
        };
        let key = (caller.link, caller.client.clone());
        room.entry(key).or_insert(member);
        self.empty_since.remove(ws);
        was_empty
    }

    pub fn leave(&mut self, ws: &str, link: u64, client: &str) {
        let key = (link, client.to_string());
        let Some(room) = self.by_ws.get_mut(ws) else {
            return;
        };
        if room.remove(&key).is_some() && room.is_empty() {
            self.by_ws.remove(ws);
            self.empty_since.insert(ws.to_string(), Instant::now());
        }
    }

    /// The client closed its socket: it leaves every room.
    pub fn leave_client(&mut self, link: u64, client: &str) {
        self.remove_members(link, Some(client));
    }

    /// The engine link closed: all of its clients leave (a new engine numbers clients anew).
    pub fn drop_link(&mut self, link: u64) {
        self.remove_members(link, None);
    }

    fn remove_members(&mut self, link: u64, client: Option<&str>) {
        let mut emptied = Vec::new();
        for (ws, room) in &mut self.by_ws {
            room.retain(|key, _| !is_member(key, link, client));
            if room.is_empty() {
                emptied.push(ws.clone());
            }
        }
        for ws in emptied {
            self.by_ws.remove(&ws);
            self.empty_since.insert(ws, Instant::now());
        }
    }

    /// The members of a room grouped per link: `(link, [client ids])`.
    pub fn targets(&self, ws: &str) -> Vec<(u64, Vec<String>)> {
        let mut by_link: BTreeMap<u64, Vec<String>> = BTreeMap::new();
        if let Some(room) = self.by_ws.get(ws) {
            for (link, client) in room.keys() {
                by_link.entry(*link).or_default().push(client.clone());
            }
        }
        for clients in by_link.values_mut() {
            clients.sort();
        }
        by_link.into_iter().collect()
    }

    /// The members of a room, oldest first.
    pub fn members(&self, ws: &str) -> Vec<Member> {
        let Some(room) = self.by_ws.get(ws) else {
            return Vec::new();
        };
        let mut out: Vec<Member> = room.values().cloned().collect();
        out.sort_by_key(|m| m.since);
        out
    }

    /// How long the room has been empty; `None` while it has members. A workspace whose room
    /// was never joined counts as idle forever.
    pub fn idle_for(&self, ws: &str) -> Option<Duration> {
        if self.by_ws.contains_key(ws) {
            return None;
        }
        let since = self.empty_since.get(ws);
        Some(since.map_or(Duration::MAX, Instant::elapsed))
    }

    /// Forgets the idle time of a workspace that was unloaded.
    pub fn forget_idle(&mut self, ws: &str) {
        self.empty_since.remove(ws);
    }
}

fn is_member(key: &RoomKey, link: u64, client: Option<&str>) -> bool {
    if key.0 != link {
        return false;
    }
    match client {
        Some(id) => key.1 == id,
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_reports_the_first_member_only() {
        let mut rooms = Rooms::default();
        assert!(rooms.join("w1", &Caller::test(1, "c1")));
        assert!(!rooms.join("w1", &Caller::test(1, "c2")));
        assert!(!rooms.join("w1", &Caller::test(1, "c1")));
        assert!(rooms.join("w2", &Caller::test(1, "c1")));
        assert_eq!(rooms.members("w1").len(), 2);
        assert!(rooms.idle_for("w1").is_none());
        assert!(rooms.idle_for("never").is_some());
    }

    #[test]
    fn targets_are_grouped_per_link() {
        let mut rooms = Rooms::default();
        rooms.join("w", &Caller::test(2, "c9"));
        rooms.join("w", &Caller::test(1, "c3"));
        rooms.join("w", &Caller::test(2, "c4"));
        let targets = rooms.targets("w");
        let want = vec![
            (1, vec!["c3".to_string()]),
            (2, vec!["c4".to_string(), "c9".to_string()]),
        ];
        assert_eq!(targets, want);
        assert!(rooms.targets("other").is_empty());
    }

    #[test]
    fn leaving() {
        let mut rooms = Rooms::default();
        rooms.join("w", &Caller::test(1, "c1"));
        rooms.join("w", &Caller::test(1, "c2"));
        rooms.join("v", &Caller::test(1, "c1"));
        rooms.join("w", &Caller::test(2, "c1"));
        rooms.leave_client(1, "c1");
        assert!(rooms.idle_for("v").is_some());
        assert_eq!(rooms.members("w").len(), 2);
        rooms.drop_link(1);
        assert_eq!(rooms.targets("w"), vec![(2, vec!["c1".to_string()])]);
        rooms.leave("w", 2, "c1");
        assert!(rooms.members("w").is_empty());
        assert!(rooms.idle_for("w").is_some());
        rooms.forget_idle("w");
    }
}
