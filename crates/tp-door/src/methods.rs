//! The door's method table (m67 §6.7; server.js:458-476): one handler per method name, the first
//! registration wins (server.js warns about the later ones), in the order server.js builds it.
//! The front door puts `devices.*` and `pair.*` first (server.js `createDeviceMethods`); the
//! table WP6 hands to `FrontDoor::bind` follows.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use serde_json::Value;

use crate::door::{Caller, Reply, ReplyFuture};

/// A method: `(params, caller)` → its reply. The call starts (and reserves its order) when the
/// handler is called; the future is awaited afterwards.
pub(crate) type Handler = Arc<dyn Fn(Value, Caller) -> ReplyFuture + Send + Sync>;
/// A `/ws` client (or a `vs:` pseudo client) went away: its id (server.js `onClientClose`).
pub(crate) type ClientCloseFn = Arc<dyn Fn(&str) + Send + Sync>;

/// An async closure as a [`Handler`].
#[cfg_attr(not(test), allow(dead_code))] // WP6 (door.rs builds the table with it)
pub(crate) fn handler<F, Fut>(f: F) -> Handler
where
    F: Fn(Value, Caller) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Reply> + Send + 'static,
{
    Arc::new(move |p: Value, c: Caller| -> ReplyFuture { Box::pin(f(p, c)) })
}

/// `FrontDoorDeps.methods`.
#[derive(Clone, Default)]
pub(crate) struct MethodTable {
    map: HashMap<&'static str, Handler>,
    order: Vec<&'static str>,
    twice: Vec<&'static str>,
    closers: Vec<ClientCloseFn>,
}

impl MethodTable {
    pub(crate) fn new() -> MethodTable {
        MethodTable::default()
    }

    /// Registers `name`; a name already present keeps its first handler.
    pub(crate) fn add(&mut self, name: &'static str, h: Handler) {
        if self.map.contains_key(name) {
            self.twice.push(name);
            return;
        }
        self.map.insert(name, h);
        self.order.push(name);
    }

    /// Runs `f(client id)` whenever a `/ws` client closes (screen/input release, hub cleanup).
    #[cfg_attr(not(test), allow(dead_code))] // WP6 (door.rs)
    pub(crate) fn on_client_close(&mut self, f: ClientCloseFn) {
        self.closers.push(f);
    }

    pub(crate) fn get(&self, name: &str) -> Option<Handler> {
        self.map.get(name).cloned()
    }

    pub(crate) fn has(&self, name: &str) -> bool {
        self.map.contains_key(name)
    }

    /// Names added more than once (server.js logs `method X defined twice; keeping the first`).
    pub(crate) fn defined_twice(&self) -> &[&'static str] {
        &self.twice
    }

    /// `other`'s methods after ours (first wins), and its close hooks after ours.
    #[cfg_attr(not(test), allow(dead_code))] // a table built in parts
    pub(crate) fn extend(&mut self, other: MethodTable) {
        let MethodTable {
            mut map,
            order,
            twice,
            closers,
        } = other;
        for name in order {
            if let Some(h) = map.remove(name) {
                self.add(name, h);
            }
        }
        self.twice.extend(twice);
        self.closers.extend(closers);
    }

    /// Every client-close hook, in registration order.
    pub(crate) fn client_closed(&self, client: &str) {
        for f in &self.closers {
            f(client);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::door::DoorError;
    use serde_json::json;
    use std::sync::Mutex;

    fn constant(v: i64) -> Handler {
        handler(move |_p, _c| async move { Ok::<Value, DoorError>(json!(v)) })
    }

    #[test]
    fn the_first_registration_wins() {
        let mut a = MethodTable::new();
        a.add("x.one", constant(1));
        a.add("x.one", constant(2));
        let mut b = MethodTable::new();
        b.add("x.one", constant(3));
        b.add("x.two", constant(4));
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let s2 = Arc::clone(&seen);
        b.on_client_close(Arc::new(move |c: &str| {
            s2.lock().unwrap().push(c.to_string())
        }));
        a.extend(b);
        assert!(a.has("x.two") && !a.has("x.three"));
        assert_eq!(a.defined_twice(), ["x.one", "x.one"]);
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let one = rt.block_on((a.get("x.one").unwrap())(json!({}), Caller::default()));
        assert_eq!(one.unwrap(), json!(1));
        let two = rt.block_on((a.get("x.two").unwrap())(json!({}), Caller::default()));
        assert_eq!(two.unwrap(), json!(4));
        a.client_closed("c1");
        assert_eq!(seen.lock().unwrap().clone(), vec!["c1".to_string()]);
    }
}
