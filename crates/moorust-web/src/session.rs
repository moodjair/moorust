//! Sessions and CSRF tokens.
//!
//! A session is a 256-bit random id in a cookie; the server keeps what it means. Each has
//! its own CSRF token, which every form must send back. Before login there is a short-lived
//! anonymous session whose only job is to carry the login form's token. A new id is made at
//! login, so an id planted in the browser before it is of no use.

use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const IDLE: Duration = Duration::from_secs(30 * 60);
/// However active, a session ends after this long.
pub const LIFETIME: Duration = Duration::from_secs(12 * 3600);
pub const ANONYMOUS: Duration = Duration::from_secs(10 * 60);
const MAX_SESSIONS: usize = 32;
const MAX_ANONYMOUS: usize = 64;

pub fn random_bytes(buf: &mut [u8]) {
    let mut done = 0;
    while done < buf.len() {
        // SAFETY: the slice is valid for the length given.
        let n = unsafe { libc::getrandom(buf[done..].as_mut_ptr().cast(), buf.len() - done, 0) };
        if n <= 0 {
            // No randomness is no session: better to stop than to hand out guessable ids.
            eprintln!("moorust-web: getrandom failed");
            std::process::exit(1);
        }
        done += n as usize;
    }
}

pub fn token() -> String {
    let mut b = [0u8; 32];
    random_bytes(&mut b);
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

/// Equal strings, in time that does not depend on where they differ.
pub fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = (a.len() != b.len()) as u8;
    for i in 0..a.len().max(b.len()) {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0xff);
    }
    diff == 0
}

pub struct Session {
    /// Empty before login.
    pub user: String,
    pub csrf: String,
    pub created: Instant,
    pub last: Instant,
    /// A message for the next page shown (after a redirect).
    pub flash: Option<String>,
}

impl Session {
    pub fn anonymous(&self) -> bool {
        self.user.is_empty()
    }
}

#[derive(Default)]
pub struct Sessions {
    map: HashMap<String, Session>,
}

impl Sessions {
    fn alive(s: &Session, now: Instant) -> bool {
        let idle = now.saturating_duration_since(s.last);
        let age = now.saturating_duration_since(s.created);
        if s.anonymous() {
            age < ANONYMOUS
        } else {
            idle < IDLE && age < LIFETIME
        }
    }

    fn sweep(&mut self, now: Instant) {
        self.map.retain(|_, s| Self::alive(s, now));
    }

    fn count(&self, anonymous: bool) -> usize {
        self.map.values().filter(|s| s.anonymous() == anonymous).count()
    }

    fn drop_oldest(&mut self, anonymous: bool) {
        let oldest = self.map.iter().filter(|(_, s)| s.anonymous() == anonymous).min_by_key(|(_, s)| s.last).map(|(k, _)| k.clone());
        if let Some(k) = oldest {
            self.map.remove(&k);
        }
    }

    /// A session for someone not logged in yet: (id, csrf token).
    pub fn start_anonymous(&mut self, now: Instant) -> (String, String) {
        self.sweep(now);
        while self.count(true) >= MAX_ANONYMOUS {
            self.drop_oldest(true);
        }
        self.insert(String::new(), now)
    }

    /// A logged-in session, with an id nobody has seen before.
    pub fn login(&mut self, user: &str, now: Instant) -> (String, String) {
        self.sweep(now);
        while self.count(false) >= MAX_SESSIONS {
            self.drop_oldest(false);
        }
        self.insert(user.to_string(), now)
    }

    fn insert(&mut self, user: String, now: Instant) -> (String, String) {
        let (id, csrf) = (token(), token());
        self.map.insert(id.clone(), Session { user, csrf: csrf.clone(), created: now, last: now, flash: None });
        (id, csrf)
    }

    /// The session for a cookie value, if it is still good; looking counts as activity.
    pub fn get(&mut self, id: &str, now: Instant) -> Option<&mut Session> {
        if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        if self.map.get(id).is_some_and(|s| !Self::alive(s, now)) {
            self.map.remove(id);
            return None;
        }
        let s = self.map.get_mut(id)?;
        s.last = now;
        Some(s)
    }

    pub fn end(&mut self, id: &str) {
        self.map.remove(id);
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.map.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_long_and_different() {
        let (a, b) = (token(), token());
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn comparison() {
        assert!(same("abc", "abc"));
        assert!(!same("abc", "abd"));
        assert!(!same("abc", "abcd"));
        assert!(!same("abcd", "abc"));
        assert!(!same("", "a"));
        assert!(same("", ""));
    }

    #[test]
    fn idle_and_lifetime() {
        let t0 = Instant::now();
        let mut s = Sessions::default();
        let (id, csrf) = s.login("root", t0);
        assert_eq!(s.get(&id, t0 + Duration::from_secs(60)).unwrap().csrf, csrf);
        // Activity keeps it alive past what the idle time alone would allow.
        let mut now = t0;
        for _ in 0..10 {
            now += Duration::from_secs(20 * 60);
            assert!(s.get(&id, now).is_some());
        }
        // Idle too long.
        now += IDLE + Duration::from_secs(1);
        assert!(s.get(&id, now).is_none());
        assert_eq!(s.len(), 0);
        // Busy forever still ends.
        let (id, _) = s.login("root", t0);
        let mut now = t0;
        let mut ended = false;
        for _ in 0..100 {
            now += Duration::from_secs(10 * 60);
            if s.get(&id, now).is_none() {
                ended = true;
                break;
            }
        }
        assert!(ended && now - t0 <= LIFETIME + Duration::from_secs(600));
    }

    #[test]
    fn bad_ids_are_nothing() {
        let t0 = Instant::now();
        let mut s = Sessions::default();
        s.login("root", t0);
        for id in ["", "x", &"a".repeat(63), &"a".repeat(65), &"g".repeat(64), "../etc/passwd"] {
            assert!(s.get(id, t0).is_none());
        }
    }

    #[test]
    fn logout_ends_it_and_login_makes_a_new_id() {
        let t0 = Instant::now();
        let mut s = Sessions::default();
        let (pre, _) = s.start_anonymous(t0);
        assert!(s.get(&pre, t0).unwrap().anonymous());
        let (id, _) = s.login("root", t0);
        assert_ne!(pre, id);
        // The id from before the login is still not a login.
        assert!(s.get(&pre, t0).unwrap().anonymous());
        s.end(&id);
        assert!(s.get(&id, t0).is_none());
    }

    #[test]
    fn anonymous_ones_expire_and_are_capped() {
        let t0 = Instant::now();
        let mut s = Sessions::default();
        let (a, _) = s.start_anonymous(t0);
        assert!(s.get(&a, t0 + ANONYMOUS + Duration::from_secs(1)).is_none());
        for _ in 0..MAX_ANONYMOUS * 3 {
            s.start_anonymous(t0);
        }
        assert!(s.len() <= MAX_ANONYMOUS);
        // Flooding with anonymous ones does not push a logged-in one out.
        let (id, _) = s.login("root", t0);
        for _ in 0..MAX_ANONYMOUS * 3 {
            s.start_anonymous(t0);
        }
        assert!(s.get(&id, t0).is_some());
    }

    #[test]
    fn logged_in_sessions_are_capped() {
        let t0 = Instant::now();
        let mut s = Sessions::default();
        for i in 0..MAX_SESSIONS * 2 {
            s.login("root", t0 + Duration::from_secs(i as u64));
        }
        assert!(s.len() <= MAX_SESSIONS);
    }
}
