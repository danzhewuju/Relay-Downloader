//! Password hashing, session-token derivation and login throttling.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use base64::Engine as _;
use rand::RngCore;
use sha2::{Digest, Sha256};

/// Hash with Argon2id and an independent 16-byte random salt.
pub fn hash_password(password: &str) -> Result<String, String> {
    let mut salt_bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut salt_bytes);
    let salt =
        SaltString::encode_b64(&salt_bytes).map_err(|error| format!("生成盐失败：{error}"))?;
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|error| format!("计算密码哈希失败：{error}"))?;
    Ok(format!("{hash}"))
}

pub fn verify_password(stored_hash: &str, password: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(stored_hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// A real hash used when the username does not exist, so an unknown account
/// costs the same Argon2 work as a wrong password.
pub fn dummy_hash() -> &'static str {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY.get_or_init(|| {
        hash_password("relay-timing-equalizer-not-a-real-password")
            .unwrap_or_else(|_| String::from("$argon2id$v=19$m=19456,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"))
    })
}

/// 256-bit random bearer token plus the SHA-256 digest that is actually stored.
pub fn generate_token() -> (String, Vec<u8>) {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let digest = token_digest(&token);
    (token, digest)
}

pub fn token_digest(token: &str) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hasher.finalize().to_vec()
}

#[derive(Debug, Clone)]
pub struct AuthUser {
    pub user_id: i64,
    pub username: String,
    pub session_id: i64,
    pub expires_at: i64,
}

/// In-memory sliding-window throttle, keyed by `ip|username`.
#[derive(Debug)]
pub struct LoginLimiter {
    entries: Mutex<HashMap<String, Vec<Instant>>>,
    window: Duration,
    max_failures: usize,
}

impl Default for LoginLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl LoginLimiter {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            window: Duration::from_secs(300),
            max_failures: 5,
        }
    }

    /// Seconds the caller should wait, if the key is currently throttled.
    pub fn retry_after(&self, key: &str) -> Option<u64> {
        let mut entries = self.entries.lock().expect("login limiter poisoned");
        let now = Instant::now();
        let failures = entries.entry(key.to_owned()).or_default();
        failures.retain(|instant| now.duration_since(*instant) < self.window);
        if failures.len() < self.max_failures {
            return None;
        }
        let oldest = failures.first().copied().unwrap_or(now);
        let waited = now.duration_since(oldest);
        let remaining = self.window.saturating_sub(waited);
        Some(remaining.as_secs().max(1))
    }

    pub fn record_failure(&self, key: &str) {
        let mut entries = self.entries.lock().expect("login limiter poisoned");
        if entries.len() > 10_000 {
            entries.retain(|_, failures| !failures.is_empty());
        }
        let failures = entries.entry(key.to_owned()).or_default();
        failures.push(Instant::now());
        if failures.len() > 32 {
            let excess = failures.len() - 32;
            failures.drain(..excess);
        }
    }

    pub fn clear(&self, key: &str) {
        let mut entries = self.entries.lock().expect("login limiter poisoned");
        entries.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_and_verifies() {
        let hash = hash_password("correct horse battery staple").unwrap();
        assert!(hash.starts_with("$argon2id$"));
        assert!(verify_password(&hash, "correct horse battery staple"));
        assert!(!verify_password(&hash, "wrong"));
        assert!(!verify_password("not-a-hash", "anything"));
    }

    #[test]
    fn salts_are_independent() {
        let a = hash_password("same-password").unwrap();
        let b = hash_password("same-password").unwrap();
        assert_ne!(a, b);
        assert!(verify_password(&a, "same-password"));
        assert!(verify_password(&b, "same-password"));
    }

    #[test]
    fn throttles_after_repeated_failures() {
        let limiter = LoginLimiter::new();
        let key = "127.0.0.1|demo";
        assert!(limiter.retry_after(key).is_none());
        for _ in 0..5 {
            limiter.record_failure(key);
        }
        assert!(limiter.retry_after(key).is_some());
        limiter.clear(key);
        assert!(limiter.retry_after(key).is_none());
    }
}
