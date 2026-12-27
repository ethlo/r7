//! `BasicAuthFactory`: requests must carry Basic credentials that match one of the configured
//! `htpasswd -B` entries.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

/// How many bcrypt checks run at once, process-wide: half the cores, at least one.
fn permits() -> &'static Arc<Semaphore> {
    static PERMITS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    PERMITS.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        Arc::new(Semaphore::new((cores / 2).max(1)))
    })
}

/// How long a request waits for a permit before it is told to come back.
const PERMIT_WAIT: Duration = Duration::from_millis(250);
const MAX_CACHE_ENTRIES: usize = 1024;
const CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const FALLBACK_COST: u32 = 10;
const DUMMY_HASH_SUFFIX: &str = "$.....................................................";
const DEFAULT_REALM: &str = "Secure Area";

/// What the check decided.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The user name the credentials belong to
    Accepted(String),
    Unauthorized,
    /// Too many checks in progress
    Busy,
}

pub struct BasicAuth {
    credentials: HashMap<String, String>,
    pub challenge: String,
    pub forward_credentials: bool,
    dummy_hash: String,
    /// SHA-256 of credentials that passed bcrypt, with the user name and the last use
    verified: Mutex<HashMap<[u8; 32], (String, Instant)>>,
}

impl BasicAuth {
    pub fn new(users: &[String], realm: Option<&str>, forward_credentials: bool) -> Self {
        let credentials: HashMap<String, String> = users
            .iter()
            .filter_map(|entry| entry.split_once(':'))
            .map(|(user, hash)| (user.to_owned(), hash.to_owned()))
            .collect();
        let realm = realm
            .filter(|r| !r.chars().all(char::is_whitespace))
            .unwrap_or(DEFAULT_REALM);
        let escaped = realm.replace('\\', "\\\\").replace('"', "\\\"");
        let cost = credentials
            .values()
            .map(|h| cost_of(h))
            .max()
            .filter(|c| *c > 0)
            .unwrap_or(FALLBACK_COST);
        Self {
            credentials,
            challenge: format!("Basic realm=\"{escaped}\""),
            forward_credentials,
            dummy_hash: format!("$2y${cost:02}{DUMMY_HASH_SUFFIX}"),
            verified: Mutex::new(HashMap::new()),
        }
    }

    /// `GF.onClientRequest` for the request's `Authorization` values.
    pub async fn check(&self, authorization: &[&str]) -> Verdict {
        // A singleton field: with two, the second would ride along unchecked
        if authorization.len() != 1 {
            return Verdict::Unauthorized;
        }
        let header = authorization[0];
        let Some(scheme) = header.get(..6).filter(|s| s.eq_ignore_ascii_case("Basic ")) else {
            return Verdict::Unauthorized;
        };
        let encoded = header[scheme.len()..].trim_matches(|c: char| c <= ' ');
        let key: [u8; 32] = Sha256::digest(encoded.as_bytes()).into();
        if let Some(user) = self.cached(&key) {
            return Verdict::Accepted(user);
        }
        let Some(decoded) = java_base64_decode(encoded) else {
            return Verdict::Unauthorized;
        };
        let decoded = String::from_utf8_lossy(&decoded).into_owned();
        let Some((user, password)) = decoded.split_once(':') else {
            return Verdict::Unauthorized;
        };
        let stored = self.credentials.get(user).cloned();
        // An unknown user still costs a bcrypt check, or timing tells which user names exist
        let hash = stored.clone().unwrap_or_else(|| self.dummy_hash.clone());
        let Ok(Ok(permit)) = tokio::time::timeout(PERMIT_WAIT, permits().clone().acquire_owned()).await else {
            return Verdict::Busy;
        };
        let password = password.to_owned();
        let matched = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            bcrypt::verify(password.as_bytes(), &hash).unwrap_or(false)
        })
        .await
        .unwrap_or(false);
        if !matched || stored.is_none() {
            return Verdict::Unauthorized;
        }
        self.remember(key, user);
        Verdict::Accepted(user.to_owned())
    }

    fn cached(&self, key: &[u8; 32]) -> Option<String> {
        let mut verified = self.verified.lock().ok()?;
        let now = Instant::now();
        match verified.get_mut(key) {
            Some((_, used)) if now.duration_since(*used) >= CACHE_TTL => {
                verified.remove(key);
                None
            }
            Some((user, used)) => {
                *used = now;
                Some(user.clone())
            }
            None => None,
        }
    }

    fn remember(&self, key: [u8; 32], user: &str) {
        let Ok(mut verified) = self.verified.lock() else {
            return;
        };
        let now = Instant::now();
        if verified.len() >= MAX_CACHE_ENTRIES {
            verified.retain(|_, (_, used)| now.duration_since(*used) < CACHE_TTL);
            if verified.len() >= MAX_CACHE_ENTRIES
                && let Some(oldest) = verified.iter().min_by_key(|(_, (_, used))| *used).map(|(k, _)| *k)
            {
                verified.remove(&oldest);
            }
        }
        verified.insert(key, (user.to_owned(), now));
    }
}

/// `BCrypt.costOf` for a validated hash; 0 for anything else.
fn cost_of(hash: &str) -> u32 {
    let start = if hash.as_bytes().get(2) == Some(&b'$') { 3 } else { 4 };
    hash.get(start..start + 2).and_then(|c| c.parse().ok()).unwrap_or(0)
}

/// `Base64.getDecoder().decode`: the standard alphabet, padding optional but exact when present,
/// nothing else allowed.
pub fn java_base64_decode(text: &str) -> Option<Vec<u8>> {
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let bytes = text.as_bytes();
    let data_end = bytes.iter().position(|&b| b == b'=').unwrap_or(bytes.len());
    let (data, padding) = bytes.split_at(data_end);
    if !padding.iter().all(|&b| b == b'=') {
        return None;
    }
    let remainder = data.len() % 4;
    match (remainder, padding.len()) {
        (1, _) => return None,
        (_, 0) => {}
        (2, 2) | (3, 1) => {}
        _ => return None,
    }
    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    for chunk in data.chunks(4) {
        let mut acc = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            acc |= value(c)? << (18 - 6 * i);
        }
        out.push((acc >> 16) as u8);
        if chunk.len() > 2 {
            out.push((acc >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(acc as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_as_java_decodes_it() {
        assert_eq!(java_base64_decode("dXNlcjpwYXNz").unwrap(), b"user:pass");
        assert_eq!(java_base64_decode("YQ==").unwrap(), b"a");
        assert_eq!(java_base64_decode("YQ").unwrap(), b"a");
        assert_eq!(java_base64_decode("YWI=").unwrap(), b"ab");
        assert!(java_base64_decode("YQ=").is_none());
        assert!(java_base64_decode("Y").is_none());
        assert!(java_base64_decode("YQ==YQ==").is_none());
        assert!(java_base64_decode("dXNl cjpw").is_none());
        assert!(java_base64_decode("dXNlcjpw-_").is_none());
    }

    #[tokio::test]
    async fn credentials_are_checked_and_remembered() {
        let hash = bcrypt::hash("s3cret", 4).unwrap();
        let auth = BasicAuth::new(&[format!("alice:{hash}")], Some("Ops \"A\""), false);
        assert_eq!(auth.challenge, "Basic realm=\"Ops \\\"A\\\"\"");
        let good = "Basic YWxpY2U6czNjcmV0";
        assert_eq!(auth.check(&[good]).await, Verdict::Accepted("alice".to_owned()));
        assert_eq!(
            auth.check(&["basic   YWxpY2U6czNjcmV0  "]).await,
            Verdict::Accepted("alice".to_owned())
        );
        assert_eq!(auth.check(&["Basic YWxpY2U6d3Jvbmc="]).await, Verdict::Unauthorized);
        assert_eq!(auth.check(&["Basic Ym9iOnMzY3JldA=="]).await, Verdict::Unauthorized);
        assert_eq!(auth.check(&[good, good]).await, Verdict::Unauthorized);
        assert_eq!(auth.check(&["Bearer x"]).await, Verdict::Unauthorized);
        assert_eq!(auth.check(&[]).await, Verdict::Unauthorized);
        assert_eq!(auth.dummy_hash.len(), 60);
    }
}
