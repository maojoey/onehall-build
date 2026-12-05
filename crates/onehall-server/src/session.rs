//! One login at the headquarters: the server token is the password, the
//! session is a random id in an `HttpOnly`, `SameSite=Lax` cookie. Sessions
//! live in memory, so a restart signs everyone out; failed logins are slowed.
use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
    time::{Duration, Instant},
};

pub const SESSION_COOKIE: &str = "onehall_session";
pub const BRANCH_COOKIE: &str = "onehall_branch";
const TTL: Duration = Duration::from_secs(7 * 24 * 3600);
const MAX_FAILS: usize = 5;
const FAIL_WINDOW: Duration = Duration::from_secs(60);
const HANDOFF_TTL: Duration = Duration::from_secs(45);
const HANDOFF_LIMIT: usize = 128;

#[derive(Debug, PartialEq, Eq)]
pub enum LoginError {
    Wrong,
    Throttled,
}

#[derive(Default)]
pub struct Sessions {
    live: Mutex<HashMap<String, Instant>>,
    fails: Mutex<VecDeque<Instant>>,
    handoffs: Mutex<HashMap<String, Handoff>>,
}

struct Handoff {
    session: String,
    host: String,
    expires: Instant,
}

fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Sessions {
    /// A new session id when `given` is the token.
    pub fn login(&self, given: &str, token: &str) -> Result<String, LoginError> {
        let now = Instant::now();
        {
            let mut f = self.fails.lock().unwrap();
            while f.front().is_some_and(|t| now.duration_since(*t) > FAIL_WINDOW) {
                f.pop_front();
            }
            if f.len() >= MAX_FAILS {
                return Err(LoginError::Throttled);
            }
        }
        if token.is_empty() || !same(given.as_bytes(), token.as_bytes()) {
            self.fails.lock().unwrap().push_back(now);
            return Err(LoginError::Wrong);
        }
        Ok(self.create())
    }

    pub fn create(&self) -> String {
        let now = Instant::now();
        let id = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
        let mut live = self.live.lock().unwrap();
        live.retain(|_, exp| *exp > now);
        live.insert(id.clone(), now + TTL);
        id
    }
    pub fn valid(&self, id: &str) -> bool {
        self.live.lock().unwrap().get(id).is_some_and(|exp| *exp > Instant::now())
    }
    pub fn logout(&self, id: &str) {
        self.live.lock().unwrap().remove(id);
    }

    pub fn issue_handoff(&self, session: String, host: &str) -> Option<String> {
        self.issue_handoff_at(session, host, Instant::now())
    }

    fn issue_handoff_at(&self, session: String, host: &str, now: Instant) -> Option<String> {
        if !self.valid(&session) {
            return None;
        }
        let mut tickets = self.handoffs.lock().unwrap();
        tickets.retain(|_, ticket| ticket.expires > now);
        if tickets.len() >= HANDOFF_LIMIT {
            return None;
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        tickets.insert(id.clone(), Handoff { session, host: host.into(), expires: now + HANDOFF_TTL });
        Some(id)
    }

    pub fn consume_handoff(&self, id: &str, host: &str) -> Option<String> {
        let ticket = {
            let now = Instant::now();
            let mut tickets = self.handoffs.lock().unwrap();
            tickets.retain(|_, ticket| ticket.expires > now);
            if tickets.get(id)?.host != host {
                return None;
            }
            tickets.remove(id)?
        };
        self.valid(&ticket.session).then_some(ticket.session)
    }
}

pub fn cookie_value(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(axum::http::header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_owned())
}

/// A `Set-Cookie` value. `max_age` of zero removes it.
pub fn set_cookie(name: &str, value: &str, max_age: u64, secure: bool, domain: Option<&str>) -> String {
    let mut c = format!("{name}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}");
    if secure {
        c.push_str("; Secure");
    }
    if let Some(d) = domain {
        c.push_str(&format!("; Domain={d}"));
    }
    c
}
pub const SESSION_MAX_AGE: u64 = TTL.as_secs();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_expires_while_the_login_remains_valid() {
        let sessions = Sessions::default();
        let session = sessions.login("test", "test").unwrap();
        let host = "intel.hall.example.test";
        let ticket = sessions.issue_handoff_at(session.clone(), host, Instant::now() - HANDOFF_TTL).unwrap();
        assert!(sessions.valid(&session));
        assert!(sessions.consume_handoff(&ticket, host).is_none());
    }

    #[test]
    fn a_right_token_opens_a_session_and_logout_ends_it() {
        let s = Sessions::default();
        let id = s.login("secret", "secret").unwrap();
        assert!(s.valid(&id));
        assert!(!s.valid("other"));
        s.logout(&id);
        assert!(!s.valid(&id));
    }

    #[test]
    fn wrong_tokens_are_refused_and_slowed_after_five() {
        let s = Sessions::default();
        for _ in 0..5 {
            assert_eq!(s.login("nope", "secret"), Err(LoginError::Wrong));
        }
        // Even the right one waits once the window is full.
        assert_eq!(s.login("secret", "secret"), Err(LoginError::Throttled));
    }

    #[test]
    fn an_empty_server_token_admits_no_one() {
        let s = Sessions::default();
        assert_eq!(s.login("", ""), Err(LoginError::Wrong));
    }

    #[test]
    fn cookies_are_read_by_name() {
        let mut h = axum::http::HeaderMap::new();
        h.insert("cookie", "a=1; onehall_session=abc; b=2".parse().unwrap());
        assert_eq!(cookie_value(&h, SESSION_COOKIE).as_deref(), Some("abc"));
        assert_eq!(cookie_value(&h, "missing"), None);
    }

    #[test]
    fn the_cookie_is_http_only_and_lax() {
        let c = set_cookie(SESSION_COOKIE, "x", 10, true, None);
        assert!(c.contains("HttpOnly") && c.contains("SameSite=Lax") && c.contains("Secure"));
        assert!(!set_cookie(SESSION_COOKIE, "x", 10, false, None).contains("Secure"));
    }
}
