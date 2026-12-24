//! The failed-auth rate limiter (m67 §6.6; server.js:401-438): a sliding log of failure instants
//! per key; a key with `max` failures inside `window` is blocked until they age out.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use crate::config::Clock;
use crate::util::lock;

/// The default: 10 failures in 10 minutes.
pub(crate) const MAX_FAILURES: usize = 10;
pub(crate) const WINDOW_MS: u64 = 10 * 60_000;

pub(crate) struct Limiter {
    max: usize,
    window_ms: u64,
    clock: Clock,
    failures: Mutex<HashMap<String, Vec<u64>>>,
}

impl Limiter {
    pub(crate) fn new(max: usize, window_ms: u64, clock: Clock) -> Limiter {
        Limiter {
            max,
            window_ms,
            clock,
            failures: Mutex::new(HashMap::new()),
        }
    }

    /// The failures of `key` still inside the window (the key is forgotten when none is).
    fn prune(&self, map: &mut HashMap<String, Vec<u64>>, key: &str, now: u64) -> usize {
        let Some(list) = map.get_mut(key) else {
            return 0;
        };
        list.retain(|t| now.saturating_sub(*t) < self.window_ms);
        let n = list.len();
        if n == 0 {
            map.remove(key);
        }
        n
    }

    pub(crate) fn is_blocked(&self, key: &str) -> bool {
        let now = self.clock.now();
        let mut map = lock(&self.failures);
        self.prune(&mut map, key, now) >= self.max
    }

    pub(crate) fn record_failure(&self, key: &str) {
        let now = self.clock.now();
        let mut map = lock(&self.failures);
        self.prune(&mut map, key, now);
        map.entry(key.to_string()).or_default().push(now);
    }

    /// Keys currently locked out (`/status.security.rateLimitedIps`).
    pub(crate) fn blocked_count(&self) -> usize {
        let now = self.clock.now();
        let mut map = lock(&self.failures);
        let keys: Vec<String> = map.keys().cloned().collect();
        let blocked = |k: &&String| self.prune(&mut map, k, now) >= self.max;
        keys.iter().filter(blocked).count()
    }

    /// Drops what aged out (run every [`Limiter::sweep_every`]).
    pub(crate) fn sweep(&self) {
        let now = self.clock.now();
        let mut map = lock(&self.failures);
        let keys: Vec<String> = map.keys().cloned().collect();
        for k in keys {
            self.prune(&mut map, &k, now);
        }
    }

    /// `min(window, 60 s)`.
    pub(crate) fn sweep_every(&self) -> Duration {
        Duration::from_millis(self.window_ms.clamp(1, 60_000))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_after_max_failures_in_the_window() {
        let clock = Clock::default();
        let l = Limiter::new(3, 1000, clock.clone());
        assert!(!l.is_blocked("a"));
        l.record_failure("a");
        l.record_failure("a");
        assert!(!l.is_blocked("a"));
        clock.advance(500);
        l.record_failure("a");
        assert!(l.is_blocked("a"));
        assert!(!l.is_blocked("b"));
        assert_eq!(l.blocked_count(), 1);
        // The first two age out: no longer blocked.
        clock.advance(500);
        assert!(!l.is_blocked("a"));
        assert_eq!(l.blocked_count(), 0);
        clock.advance(500);
        l.sweep();
        assert!(lock(&l.failures).is_empty());
        assert_eq!(l.sweep_every(), Duration::from_millis(1000));
        let default = Limiter::new(MAX_FAILURES, WINDOW_MS, clock);
        assert_eq!(default.sweep_every(), Duration::from_secs(60));
    }
}
