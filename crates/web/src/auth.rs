//! Logging in to the web UI.
//!
//! One password protects the UI. It is stored only as an Argon2id hash (the
//! OWASP Password Storage Cheat Sheet's minimum: 19 MiB, 2 passes, 1 lane,
//! the `argon2` crate's defaults; RFC 9106 also names Argon2id). On first
//! start SeedSync makes up a random password and prints it once in the log,
//! the way qBittorrent does; the UI then asks for a new one.
//!
//! A login gives a random 256-bit session token in an `HttpOnly`,
//! `SameSite=Strict` cookie. Sessions live in memory (a restart logs
//! everyone out) and expire after 30 days without use. After five wrong
//! passwords from one address, that address waits 15 minutes; hashing runs
//! at most two at a time so a flood of guesses can't starve the machine.

use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use argon2::{Algorithm, Argon2, Params, Version};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

/// Name of the session cookie.
pub const COOKIE: &str = "seedsync_session";
/// Shortest password accepted.
pub const MIN_PASSWORD_LEN: usize = 8;
/// How long a session lasts without being used.
pub const SESSION_IDLE: Duration = Duration::from_secs(30 * 24 * 3600);
const MAX_FAILURES: u32 = 5;
const LOCKOUT: Duration = Duration::from_secs(15 * 60);
const MAX_SESSIONS: usize = 1000;

/// The Argon2id settings new hashes use (OWASP minimum).
fn hasher() -> Argon2<'static> {
    let params = Params::new(
        Params::DEFAULT_M_COST,
        Params::DEFAULT_T_COST,
        Params::DEFAULT_P_COST,
        None,
    )
    .unwrap_or_default();
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

/// Hashes a password into a PHC string (`$argon2id$v=19$...`) with a fresh
/// random salt.
pub fn hash_password(password: &str) -> Result<String, String> {
    hasher()
        .hash_password(password.as_bytes())
        .map(|h| h.to_string())
        .map_err(|e| format!("could not hash the password: {e}"))
}

/// True if `password` matches the PHC string `hash`.
pub fn verify_password(password: &str, hash: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|h| hasher().verify_password(password.as_bytes(), &h).is_ok())
}

/// A random password for first start: 20 characters from 32 easy-to-read
/// ones (100 bits).
pub fn generate_password() -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijkmnpqrstuvwxyz23456789";
    rand::random::<[u8; 20]>()
        .iter()
        .map(|b| char::from(ALPHABET[usize::from(b & 31)]))
        .collect()
}

/// Checks a new password; the message is shown to the user.
pub fn check_new_password(password: &str) -> Result<(), String> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(format!(
            "the password must be at least {MIN_PASSWORD_LEN} characters"
        ));
    }
    if password.len() > 1024 {
        return Err("the password is too long".into());
    }
    Ok(())
}

/// Why a login was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginError {
    /// Wrong password.
    Wrong,
    /// Too many wrong passwords from this address; try again after this.
    LockedOut(Duration),
}

#[derive(Debug, Default)]
struct Failures {
    count: u32,
    first: Option<Instant>,
    locked_until: Option<Instant>,
}

#[derive(Debug)]
struct Inner {
    hash: RwLock<String>,
    temporary: std::sync::atomic::AtomicBool,
    from_env: bool,
    /// SHA-256 of each session token → last use.
    sessions: Mutex<HashMap<[u8; 32], Instant>>,
    failures: Mutex<HashMap<IpAddr, Failures>>,
    hashing: Semaphore,
}

/// The login state shared by every request.
#[derive(Debug, Clone)]
pub struct Auth(Arc<Inner>);

fn token_key(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

impl Auth {
    /// Login with the password whose hash is `hash`. `temporary` marks a
    /// generated password the user should change.
    pub fn new(hash: String, temporary: bool) -> Self {
        Self::build(hash, temporary, false)
    }

    /// A login whose password comes from `SEEDSYNC_WEB_PASSWORD`, which sets
    /// it again on every start.
    pub fn from_env(hash: String) -> Self {
        Self::build(hash, false, true)
    }

    fn build(hash: String, temporary: bool, from_env: bool) -> Self {
        Self(Arc::new(Inner {
            hash: RwLock::new(hash),
            temporary: temporary.into(),
            from_env,
            sessions: Mutex::default(),
            failures: Mutex::default(),
            hashing: Semaphore::new(2),
        }))
    }

    /// True while the password is the generated one.
    pub fn is_temporary(&self) -> bool {
        self.0.temporary.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// True when `SEEDSYNC_WEB_PASSWORD` sets the password on every start, so
    /// a password changed on the page only lasts until then.
    pub fn is_from_env(&self) -> bool {
        self.0.from_env
    }

    fn current_hash(&self) -> String {
        self.0.hash.read().map(|h| h.clone()).unwrap_or_default()
    }

    /// Runs an Argon2 job off the async threads, at most two at a time.
    async fn hashing<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let _permit = self.0.hashing.acquire().await.ok()?;
        tokio::task::spawn_blocking(f).await.ok()
    }

    /// Checks a password and returns a new session token.
    pub async fn login(&self, ip: IpAddr, password: String) -> Result<String, LoginError> {
        // Each try counts as a failure before it is checked, under the same
        // lock as the lock-out test, so guesses sent all at once can't get
        // more than MAX_FAILURES checks. A right password clears the count.
        self.count_try(ip, Instant::now())
            .map_err(LoginError::LockedOut)?;
        let hash = self.current_hash();
        let ok = self
            .hashing(move || verify_password(&password, &hash))
            .await
            .unwrap_or(false);
        if !ok {
            return Err(LoginError::Wrong);
        }
        if let Ok(mut f) = self.0.failures.lock() {
            f.remove(&ip);
        }
        Ok(self.new_session())
    }

    /// Counts a try from `ip`, or says how long it is locked out.
    fn count_try(&self, ip: IpAddr, now: Instant) -> Result<(), Duration> {
        let Ok(mut all) = self.0.failures.lock() else {
            return Err(LOCKOUT);
        };
        // Forget addresses that stopped trying.
        all.retain(|_, f| {
            f.locked_until.is_some_and(|t| t > now)
                || f.first.is_some_and(|t| now.duration_since(t) < LOCKOUT)
        });
        let f = all.entry(ip).or_default();
        if let Some(until) = f.locked_until.filter(|t| *t > now) {
            return Err(until - now);
        }
        if f.first.is_none_or(|t| now.duration_since(t) >= LOCKOUT) {
            *f = Failures {
                count: 0,
                first: Some(now),
                locked_until: None,
            };
        }
        f.count += 1;
        if f.count >= MAX_FAILURES {
            f.locked_until = Some(now + LOCKOUT);
            tracing::warn!(%ip, "too many wrong web UI passwords; this address waits 15 minutes");
        }
        Ok(())
    }

    fn new_session(&self) -> String {
        let token: String = rand::random::<[u8; 32]>()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if let Ok(mut s) = self.0.sessions.lock() {
            let now = Instant::now();
            s.retain(|_, used| now.duration_since(*used) < SESSION_IDLE);
            if s.len() >= MAX_SESSIONS
                && let Some(oldest) = s.iter().min_by_key(|(_, t)| **t).map(|(k, _)| *k)
            {
                s.remove(&oldest);
            }
            s.insert(token_key(&token), now);
        }
        token
    }

    /// True (and the session's clock restarts) if `token` is a live session.
    pub fn check(&self, token: &str) -> bool {
        let Ok(mut s) = self.0.sessions.lock() else {
            return false;
        };
        let now = Instant::now();
        match s.get_mut(&token_key(token)) {
            Some(used) if now.duration_since(*used) < SESSION_IDLE => {
                *used = now;
                true
            }
            Some(_) => {
                s.remove(&token_key(token));
                false
            }
            None => false,
        }
    }

    /// Ends one session.
    pub fn logout(&self, token: &str) {
        if let Ok(mut s) = self.0.sessions.lock() {
            s.remove(&token_key(token));
        }
    }

    /// Checks the current password and hashes the new one. Returns the new
    /// hash to save; [`Auth::set_hash`] applies it.
    pub async fn new_hash(&self, current: String, new: String) -> Result<String, String> {
        check_new_password(&new)?;
        let hash = self.current_hash();
        self.hashing(move || {
            if verify_password(&current, &hash) {
                hash_password(&new)
            } else {
                Err("the current password is wrong".into())
            }
        })
        .await
        .unwrap_or_else(|| Err("could not check the password".into()))
    }

    /// Uses a new password hash. Every session but `keep` ends.
    pub fn set_hash(&self, hash: String, keep: Option<&str>) {
        if let Ok(mut h) = self.0.hash.write() {
            *h = hash;
        }
        self.0
            .temporary
            .store(false, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut s) = self.0.sessions.lock() {
            let kept = keep.map(token_key);
            s.retain(|k, _| Some(*k) == kept);
        }
    }
}

/// The session token in a `Cookie` header, if any.
pub fn token_from_cookies(header: &str) -> Option<&str> {
    header.split(';').find_map(|part| {
        let (name, value) = part.trim().split_once('=')?;
        (name == COOKIE && !value.is_empty()).then_some(value)
    })
}

/// The `Set-Cookie` value for a new session. `secure` when the page was
/// opened over HTTPS (a reverse proxy says so).
pub fn session_cookie(token: &str, secure: bool) -> String {
    format!(
        "{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}{}",
        SESSION_IDLE.as_secs(),
        if secure { "; Secure" } else { "" }
    )
}

/// The `Set-Cookie` value that removes the session cookie.
pub fn clear_cookie() -> String {
    format!("{COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    const IP: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 9));

    #[test]
    fn hashes_are_argon2id_and_salted() {
        let a = hash_password("correct horse").unwrap();
        let b = hash_password("correct horse").unwrap();
        assert!(a.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"), "{a}");
        assert_ne!(a, b, "each hash has its own salt");
        assert!(verify_password("correct horse", &a));
        assert!(!verify_password("correct horsE", &a));
        assert!(!verify_password("x", "not a hash"));
    }

    #[test]
    fn generated_passwords_are_long_and_varied() {
        let a = generate_password();
        assert_eq!(a.len(), 20);
        assert!(
            a.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        );
        assert_ne!(a, generate_password());
        assert!(check_new_password(&a).is_ok());
        assert!(check_new_password("short").is_err());
    }

    #[test]
    fn cookies() {
        assert_eq!(
            token_from_cookies("a=1; seedsync_session=abc; b=2"),
            Some("abc")
        );
        assert_eq!(token_from_cookies("seedsync_session="), None);
        assert_eq!(token_from_cookies("other=x"), None);
        let c = session_cookie("t", false);
        assert!(c.contains("HttpOnly") && c.contains("SameSite=Strict") && !c.contains("Secure"));
        assert!(session_cookie("t", true).ends_with("; Secure"));
    }

    #[tokio::test]
    async fn login_sessions_and_lockout() {
        let auth = Auth::new(hash_password("right password").unwrap(), true);
        assert!(auth.is_temporary());
        let token = auth.login(IP, "right password".into()).await.unwrap();
        assert_eq!(token.len(), 64);
        assert!(auth.check(&token));
        assert!(!auth.check("forged"));
        auth.logout(&token);
        assert!(!auth.check(&token));

        for _ in 0..MAX_FAILURES {
            assert_eq!(auth.login(IP, "guess".into()).await, Err(LoginError::Wrong));
        }
        // Locked out, even with the right password.
        assert!(matches!(
            auth.login(IP, "right password".into()).await,
            Err(LoginError::LockedOut(_))
        ));
        // Another address is not.
        let other = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2));
        assert!(auth.login(other, "right password".into()).await.is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn guesses_sent_at_once_cannot_get_past_the_lockout() {
        let auth = Auth::new(hash_password("right password").unwrap(), false);
        let tries: Vec<_> = (0..20)
            .map(|_| {
                let auth = auth.clone();
                tokio::spawn(async move { auth.login(IP, "guess".into()).await })
            })
            .collect();
        let mut checked = 0;
        for t in tries {
            if t.await.unwrap() == Err(LoginError::Wrong) {
                checked += 1;
            }
        }
        // Each guess that was really checked counts; the rest were refused
        // unchecked. Never more than the limit.
        assert_eq!(checked, MAX_FAILURES);
    }

    #[tokio::test]
    async fn changing_the_password_ends_other_sessions() {
        let auth = Auth::new(hash_password("first password").unwrap(), true);
        let mine = auth.login(IP, "first password".into()).await.unwrap();
        let other = auth.login(IP, "first password".into()).await.unwrap();
        assert!(
            auth.new_hash("wrong".into(), "second password".into())
                .await
                .is_err()
        );
        assert!(
            auth.new_hash("first password".into(), "short".into())
                .await
                .is_err()
        );
        let hash = auth
            .new_hash("first password".into(), "second password".into())
            .await
            .unwrap();
        auth.set_hash(hash, Some(&mine));
        assert!(!auth.is_temporary());
        assert!(auth.check(&mine));
        assert!(!auth.check(&other));
        assert!(auth.login(IP, "first password".into()).await.is_err());
        assert!(auth.login(IP, "second password".into()).await.is_ok());
    }
}
