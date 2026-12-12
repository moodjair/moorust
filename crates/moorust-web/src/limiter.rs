//! Limits on failed logins: per account and per address, and for everybody together. After
//! a few free tries each failure doubles the wait, up to a quarter of an hour. A success
//! clears that name's count.

use std::collections::HashMap;
use std::time::{Duration, Instant};

const MAX_KEYS: usize = 4096;
const FREE: u32 = 3;
const FIRST: Duration = Duration::from_secs(2);
const TOP: Duration = Duration::from_secs(15 * 60);
/// Everybody together: a flood of guesses against many names is slowed too.
const GLOBAL_FREE: u32 = 12;
const GLOBAL_FIRST: Duration = Duration::from_secs(1);
const GLOBAL_TOP: Duration = Duration::from_secs(5 * 60);
/// A count older than this is forgotten.
const FORGET: Duration = Duration::from_secs(3600);

#[derive(Clone, Copy)]
struct Count {
    fails: u32,
    last: Instant,
}

#[derive(Default)]
pub struct Limiter {
    keys: HashMap<String, Count>,
    global: Option<Count>,
}

fn wait(fails: u32, free: u32, first: Duration, top: Duration) -> Duration {
    if fails < free {
        return Duration::ZERO;
    }
    let doublings = (fails - free).min(20);
    first.saturating_mul(1u32 << doublings).min(top)
}

impl Limiter {
    fn blocked_for(count: Option<Count>, now: Instant, free: u32, first: Duration, top: Duration) -> Duration {
        let Some(c) = count else { return Duration::ZERO };
        if now.saturating_duration_since(c.last) > FORGET {
            return Duration::ZERO;
        }
        wait(c.fails, free, first, top).saturating_sub(now.saturating_duration_since(c.last))
    }

    /// Ok if a try is allowed now for all of these names, else how long to wait.
    pub fn check(&self, keys: &[&str], now: Instant) -> Result<(), Duration> {
        let mut longest = Self::blocked_for(self.global, now, GLOBAL_FREE, GLOBAL_FIRST, GLOBAL_TOP);
        for k in keys {
            longest = longest.max(Self::blocked_for(self.keys.get(*k).copied(), now, FREE, FIRST, TOP));
        }
        if longest.is_zero() {
            Ok(())
        } else {
            Err(longest)
        }
    }

    pub fn fail(&mut self, keys: &[&str], now: Instant) {
        if self.keys.len() >= MAX_KEYS {
            self.keys.retain(|_, c| now.saturating_duration_since(c.last) <= FORGET);
            // Still full of live entries: make room by dropping the oldest.
            while self.keys.len() >= MAX_KEYS {
                let Some(k) = self.keys.iter().min_by_key(|(_, c)| c.last).map(|(k, _)| k.clone()) else { break };
                self.keys.remove(&k);
            }
        }
        for k in keys {
            let c = self.keys.entry((*k).to_string()).or_insert(Count { fails: 0, last: now });
            if now.saturating_duration_since(c.last) > FORGET {
                c.fails = 0;
            }
            *c = Count { fails: c.fails.saturating_add(1), last: now };
        }
        let g = self.global.filter(|c| now.saturating_duration_since(c.last) <= FORGET).map_or(0, |c| c.fails);
        self.global = Some(Count { fails: g.saturating_add(1), last: now });
    }

    /// The account got in: its own count (and the address') starts again.
    pub fn success(&mut self, keys: &[&str]) {
        for k in keys {
            self.keys.remove(*k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_tries_then_growing_waits() {
        let t0 = Instant::now();
        let mut l = Limiter::default();
        let k = ["user:root"];
        for _ in 0..FREE {
            assert!(l.check(&k, t0).is_ok());
            l.fail(&k, t0);
        }
        let w1 = l.check(&k, t0).unwrap_err();
        assert_eq!(w1, FIRST);
        // After waiting it is allowed once more; another failure doubles the wait.
        let t1 = t0 + w1;
        assert!(l.check(&k, t1).is_ok());
        l.fail(&k, t1);
        assert_eq!(l.check(&k, t1).unwrap_err(), FIRST * 2);
        // Many failures: capped.
        let mut t = t1;
        for _ in 0..40 {
            l.fail(&k, t);
            t += Duration::from_secs(1);
        }
        assert!(l.check(&k, t).unwrap_err() <= TOP);
    }

    #[test]
    fn another_name_is_not_blocked_but_the_address_is_shared() {
        let t0 = Instant::now();
        let mut l = Limiter::default();
        for _ in 0..FREE {
            l.fail(&["user:root", "ip:1.2.3.4"], t0);
        }
        assert!(l.check(&["user:root"], t0).is_err());
        assert!(l.check(&["user:budi"], t0).is_ok());
        // The same address under another name is blocked too.
        assert!(l.check(&["user:budi", "ip:1.2.3.4"], t0).is_err());
    }

    #[test]
    fn success_clears_and_time_forgives() {
        let t0 = Instant::now();
        let mut l = Limiter::default();
        for _ in 0..FREE + 2 {
            l.fail(&["user:a"], t0);
        }
        assert!(l.check(&["user:a"], t0).is_err());
        l.success(&["user:a"]);
        assert!(l.check(&["user:a"], t0).is_ok());
        for _ in 0..FREE + 2 {
            l.fail(&["user:a"], t0);
        }
        assert!(l.check(&["user:a"], t0 + FORGET + Duration::from_secs(1)).is_ok());
    }

    #[test]
    fn a_flood_of_names_hits_the_global_limit() {
        let t0 = Instant::now();
        let mut l = Limiter::default();
        for i in 0..GLOBAL_FREE + 3 {
            let name = format!("user:n{}", i);
            assert!(i < GLOBAL_FREE || l.check(&[&name], t0).is_err());
            l.fail(&[&name], t0);
        }
        assert!(l.check(&["user:somebody-new"], t0).is_err());
        // And it passes with time.
        assert!(l.check(&["user:somebody-new"], t0 + GLOBAL_TOP + Duration::from_secs(1)).is_ok());
    }

    #[test]
    fn memory_is_bounded() {
        let t0 = Instant::now();
        let mut l = Limiter::default();
        for i in 0..MAX_KEYS * 2 {
            l.fail(&[&format!("user:{}", i)], t0 + Duration::from_millis(i as u64));
        }
        assert!(l.keys.len() <= MAX_KEYS);
    }
}
