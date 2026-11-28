//! In-memory sliding-window rate limiter, bounded in size.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_KEYS: usize = 10_000;
const CLEANUP_EVERY: Duration = Duration::from_secs(60);

pub struct RateLimiter {
    pub max_requests: u32,
    pub window: Duration,
    state: Mutex<State>,
}

struct State {
    map: HashMap<String, VecDeque<Instant>>,
    last_cleanup: Instant,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Allowed { remaining: u32 },
    Limited { retry_after: Duration },
}

impl RateLimiter {
    pub fn new(max_requests: u32, window: Duration) -> Self {
        Self {
            max_requests,
            window,
            state: Mutex::new(State { map: HashMap::new(), last_cleanup: Instant::now() }),
        }
    }

    pub fn check(&self, key: &str) -> Decision {
        self.check_at(key, Instant::now())
    }

    fn check_at(&self, key: &str, now: Instant) -> Decision {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if now.duration_since(st.last_cleanup) > CLEANUP_EVERY {
            let window = self.window;
            st.map.retain(|_, q| {
                prune(q, now, window);
                !q.is_empty()
            });
            st.last_cleanup = now;
        }
        if st.map.len() >= MAX_KEYS && !st.map.contains_key(key) {
            // Memory-exhaustion guard: drop an arbitrary entry.
            if let Some(k) = st.map.keys().next().cloned() {
                st.map.remove(&k);
            }
        }
        let q = st.map.entry(key.to_owned()).or_default();
        prune(q, now, self.window);
        if q.len() >= self.max_requests as usize {
            let oldest = q.front().copied().unwrap_or(now);
            let retry_after = (oldest + self.window).saturating_duration_since(now);
            return Decision::Limited { retry_after };
        }
        q.push_back(now);
        Decision::Allowed { remaining: self.max_requests - q.len() as u32 }
    }

    /// Number of requests currently counted for `key` (does not consume a slot).
    pub fn peek(&self, key: &str) -> u32 {
        let now = Instant::now();
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.map
            .get(key)
            .map(|q| q.iter().filter(|t| now.duration_since(**t) < self.window).count() as u32)
            .unwrap_or(0)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.state.lock().map(|s| s.map.len()).unwrap_or(0)
    }
}

fn prune(q: &mut VecDeque<Instant>, now: Instant, window: Duration) {
    while let Some(t) = q.front() {
        if now.duration_since(*t) >= window {
            q.pop_front();
        } else {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_then_limits_then_recovers() {
        let rl = RateLimiter::new(2, Duration::from_secs(10));
        let t0 = Instant::now();
        assert_eq!(rl.check_at("a", t0), Decision::Allowed { remaining: 1 });
        assert_eq!(rl.check_at("a", t0), Decision::Allowed { remaining: 0 });
        assert!(matches!(rl.check_at("a", t0), Decision::Limited { .. }));
        // other keys are independent
        assert_eq!(rl.check_at("b", t0), Decision::Allowed { remaining: 1 });
        // window passes
        let later = t0 + Duration::from_secs(11);
        assert_eq!(rl.check_at("a", later), Decision::Allowed { remaining: 1 });
    }

    #[test]
    fn retry_after_is_bounded_by_window() {
        let rl = RateLimiter::new(1, Duration::from_secs(10));
        let t0 = Instant::now();
        rl.check_at("a", t0);
        match rl.check_at("a", t0 + Duration::from_secs(4)) {
            Decision::Limited { retry_after } => {
                assert!(retry_after <= Duration::from_secs(6));
                assert!(retry_after > Duration::from_secs(5));
            }
            d => panic!("unexpected {d:?}"),
        }
    }

    #[test]
    fn key_space_is_bounded() {
        let rl = RateLimiter::new(5, Duration::from_secs(60));
        for i in 0..(MAX_KEYS + 500) {
            rl.check(&format!("ip-{i}"));
        }
        assert!(rl.len() <= MAX_KEYS);
    }
}
