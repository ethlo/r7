//! `ClientCredentials`: the client's Basic pair, taken as an OAuth client id and secret, is
//! exchanged for an access token at one configured token endpoint (the client credentials grant,
//! RFC 6749 §4.4), and the upstream is sent `Authorization: Bearer <token>` in its place.
//!
//! The token endpoint and the issuer are fixed by configuration: the caller never chooses where
//! its credentials are checked. The token that comes back is verified by `JwtAuth`'s rules
//! ([`Verifier`]) before it is used.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{Semaphore, watch};

use crate::basic_auth::java_base64_decode;
use crate::jwt::{Claims, KeySource, Refusal, Verifier};

pub const IDENTITY_SCHEME: &str = "client_credentials";
const DEFAULT_REALM: &str = "Secure Area";
const BASIC: &str = "Basic ";

/// A token is used only until this long before it expires, so an upstream is never handed one
/// that runs out while the request is on its way or being processed.
const EXPIRY_MARGIN: Duration = Duration::from_secs(30);
/// The longest a token is cached, whatever its `exp` says.
const MAX_CACHE_DURATION: Duration = Duration::from_secs(24 * 60 * 60);
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long an exchange waits for a slot before the request is answered `503`: long enough to
/// ride out a burst of reconnecting clients, short enough that a flood is shed, not queued.
const PERMIT_WAIT: Duration = Duration::from_millis(250);
/// How long a request waits for an exchange in progress: the exchange is bounded by the permit
/// wait and the connect and response timeouts, and a slow key fetch may add to that.
const EXCHANGE_WAIT: Duration = Duration::from_secs(15);
/// A token response is a few kilobytes at most; anything larger is not one, and is not read.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
/// Housekeeping, not a defence: only successful exchanges are cached, so failed guesses cannot
/// grow it.
const MAX_CACHED_TOKENS: usize = 10_000;
/// JwtAuth's defaults, which the returned token is verified with.
const CLOCK_SKEW_SECONDS: i64 = 60;
pub const JWKS_CACHE_DURATION: Duration = Duration::from_secs(300);

/// What the check decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Accepted(Token),
    /// `401` with the Basic challenge: the identity provider refused the credentials, or the
    /// request carried none it could be asked about
    Unauthorized,
    /// `503` with `Retry-After: 1`: no verdict on the credentials
    Unavailable,
}

/// An access token, and who it says the caller is.
#[derive(Clone, PartialEq, Eq)]
pub struct Token {
    pub value: Arc<str>,
    pub issuer: Option<String>,
    pub subject: String,
    pub username: String,
    /// When to stop sending it: [`EXPIRY_MARGIN`] before it expires
    use_until: Instant,
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Token")
            .field("issuer", &self.issuer)
            .field("subject", &self.subject)
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

/// How an exchange ended, for every request that waited on it.
#[derive(Clone)]
enum Outcome {
    Token(Token),
    /// The identity provider refused the credentials
    Refused,
    /// No verdict on them
    Unavailable,
}

pub struct Settings {
    pub token_url: String,
    pub issuer: String,
    pub audience: String,
    pub scope: Option<String>,
    pub realm: Option<String>,
    pub max_concurrent_exchanges: usize,
    /// How long the response may take once connected; [`RESPONSE_TIMEOUT`] outside tests
    pub response_timeout: Duration,
}

pub struct ClientCredentials {
    pub challenge: String,
    inner: Arc<Inner>,
}

impl std::fmt::Debug for ClientCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientCredentials")
            .field("token_url", &self.inner.shown_url)
            .finish_non_exhaustive()
    }
}

struct Inner {
    token_url: String,
    /// The token URL as log lines show it: without its query
    shown_url: String,
    /// `grant_type=client_credentials`, and the scope when one is configured
    form: String,
    verifier: Verifier,
    permits: Arc<Semaphore>,
    tokens: Mutex<HashMap<[u8; 32], Token>>,
    /// The exchanges in progress, by the digest of their credentials
    in_flight: Mutex<HashMap<[u8; 32], watch::Receiver<Option<Outcome>>>>,
    warned: AtomicBool,
    response_timeout: Duration,
}

impl ClientCredentials {
    pub fn new(settings: Settings, jwks_url: String) -> Self {
        let keys = Arc::new(KeySource::remote(jwks_url, JWKS_CACHE_DURATION));
        Self::with_key_source(settings, keys)
    }

    /// With the given key source in place of the one `jwks_url` names
    pub fn with_key_source(settings: Settings, keys: Arc<KeySource>) -> Self {
        let realm = settings
            .realm
            .as_deref()
            .filter(|r| !r7_config::validation::is_blank(r))
            .unwrap_or(DEFAULT_REALM);
        let escaped = realm.replace('\\', "\\\\").replace('"', "\\\"");
        let mut form = "grant_type=client_credentials".to_owned();
        if let Some(scope) = &settings.scope {
            form.push_str("&scope=");
            form.extend(url::form_urlencoded::byte_serialize(scope.as_bytes()));
        }
        let issuers = HashMap::from([(settings.issuer, keys)]);
        Self {
            challenge: format!("Basic realm=\"{escaped}\""),
            inner: Arc::new(Inner {
                shown_url: r7_core::filters::configs::without_query(&settings.token_url).to_owned(),
                token_url: settings.token_url,
                form,
                verifier: Verifier::new(issuers, settings.audience, CLOCK_SKEW_SECONDS),
                permits: Arc::new(Semaphore::new(settings.max_concurrent_exchanges.max(1))),
                tokens: Mutex::new(HashMap::new()),
                in_flight: Mutex::new(HashMap::new()),
                warned: AtomicBool::new(false),
                response_timeout: settings.response_timeout,
            }),
        }
    }

    /// The client request stage, given every `Authorization` value of the request. A cached
    /// token, or one from an exchange: concurrent requests with the same credentials share one,
    /// and a failed exchange is never cached, so the next request tries again.
    pub async fn check(&self, authorization: &[&str]) -> Verdict {
        // A singleton field (RFC 9110 §11.6.2): with two, the second would ride along unchecked
        let [header] = authorization else {
            return Verdict::Unauthorized;
        };
        let Some(scheme) = header.get(..BASIC.len()).filter(|s| s.eq_ignore_ascii_case(BASIC)) else {
            return Verdict::Unauthorized;
        };
        let encoded = header[scheme.len()..].trim_matches(|c: char| c <= ' ');
        if encoded.is_empty() {
            return Verdict::Unauthorized;
        }
        // A digest, so that neither map holds the credentials themselves
        let key: [u8; 32] = Sha256::digest(encoded.as_bytes()).into();
        if let Some(token) = self.inner.cached(&key) {
            return Verdict::Accepted(token);
        }
        let Some((client_id, client_secret)) = credentials(encoded) else {
            return Verdict::Unauthorized;
        };
        let mut waiting = match self.inner.join_or_start(key, client_id, client_secret) {
            Joined::Cached(token) => return Verdict::Accepted(token),
            Joined::Waiting(waiting) => waiting,
        };
        let outcome = tokio::time::timeout(EXCHANGE_WAIT, waiting.wait_for(Option::is_some)).await;
        match outcome {
            Ok(Ok(outcome)) => match outcome.as_ref() {
                Some(Outcome::Token(token)) => Verdict::Accepted(token.clone()),
                Some(Outcome::Refused) => Verdict::Unauthorized,
                Some(Outcome::Unavailable) | None => Verdict::Unavailable,
            },
            // Timed out, or the exchange ended without an outcome
            _ => Verdict::Unavailable,
        }
    }

    /// Tokens held, for tests
    pub fn cached_tokens(&self) -> usize {
        self.inner.tokens.lock().map_or(0, |t| t.len())
    }
}

/// The client id and secret in a Basic credential, both present and not empty.
fn credentials(encoded: &str) -> Option<(String, String)> {
    let decoded = java_base64_decode(encoded)?;
    let decoded = String::from_utf8_lossy(&decoded);
    let (id, secret) = decoded.split_once(':')?;
    if id.is_empty() || secret.is_empty() {
        return None;
    }
    Some((id.to_owned(), secret.to_owned()))
}

/// Takes the exchange out of the in-progress map however its task ends, a panic included, so a
/// later request for the same credentials starts a new one rather than waiting on a dead one.
struct InFlight {
    inner: Arc<Inner>,
    key: [u8; 32],
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Ok(mut in_flight) = self.inner.in_flight.lock() {
            in_flight.remove(&self.key);
        }
    }
}

impl Inner {
    fn cached(&self, key: &[u8; 32]) -> Option<Token> {
        let mut tokens = self.tokens.lock().ok()?;
        match tokens.get(key) {
            Some(token) if Instant::now() < token.use_until => Some(token.clone()),
            Some(_) => {
                tokens.remove(key);
                None
            }
            None => None,
        }
    }

    fn remember(&self, key: [u8; 32], token: &Token) {
        let now = Instant::now();
        if token.use_until <= now {
            return;
        }
        let Ok(mut tokens) = self.tokens.lock() else {
            return;
        };
        if tokens.len() >= MAX_CACHED_TOKENS && !tokens.contains_key(&key) {
            tokens.retain(|_, t| now < t.use_until);
            if tokens.len() >= MAX_CACHED_TOKENS
                && let Some(soonest) = tokens.iter().min_by_key(|(_, t)| t.use_until).map(|(k, _)| *k)
            {
                tokens.remove(&soonest);
            }
        }
        tokens.insert(key, token.clone());
    }

    /// The exchange in progress for these credentials, or a new one. The exchange runs in a task
    /// of its own: a request whose client went away drops only its wait, never the exchange
    /// that other requests are waiting on.
    fn join_or_start(self: &Arc<Self>, key: [u8; 32], client_id: String, client_secret: String) -> Joined {
        let mut in_flight = match self.in_flight.lock() {
            Ok(in_flight) => in_flight,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(waiting) = in_flight.get(&key) {
            return Joined::Waiting(waiting.clone());
        }
        // Again under the lock: an exchange that ended since this request missed the cache has
        // cached its token before it left the map
        if let Some(token) = self.cached(&key) {
            return Joined::Cached(token);
        }
        let (done, waiting) = watch::channel(None);
        in_flight.insert(key, waiting.clone());
        drop(in_flight);
        let inner = self.clone();
        tokio::spawn(async move {
            let _in_flight = InFlight {
                inner: inner.clone(),
                key,
            };
            let outcome = inner.exchange(&client_id, &client_secret).await;
            if let Outcome::Token(token) = &outcome {
                // Cached before the exchange leaves the map, so no request finds neither
                inner.remember(key, token);
            }
            drop(_in_flight);
            let _ = done.send(Some(outcome));
        });
        Joined::Waiting(waiting)
    }

    async fn exchange(&self, client_id: &str, client_secret: &str) -> Outcome {
        // Held until the token is verified: the exchange is not over when the response head
        // arrives, and a cap that let go then would not bound the work
        let Ok(Ok(_permit)) = tokio::time::timeout(PERMIT_WAIT, self.permits.clone().acquire_owned()).await else {
            return Outcome::Unavailable;
        };
        let deadline = CONNECT_TIMEOUT + self.response_timeout;
        // The whole response within the deadline, its body included: an endpoint that sends a
        // head and then stalls must not hold the request
        let answer = match tokio::time::timeout(deadline, self.post(client_id, client_secret)).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(reason)) => return self.unexpected(&reason),
            Err(_) => {
                return self.unexpected(&format!(
                    "the token endpoint did not answer in full within {} s",
                    deadline.as_secs()
                ));
            }
        };
        let (status, body) = match answer {
            Answer::Refused => return Outcome::Refused,
            Answer::Read(status, body) => (status, body),
        };
        let body = serde_json::from_slice::<Value>(&body).ok().and_then(|v| match v {
            Value::Object(map) => Some(map),
            _ => None,
        });
        match status {
            200 => match body {
                Some(body) => self.verify(&body, client_id).await,
                None => self.unexpected("the token endpoint answered 200 without a JSON object"),
            },
            400 => {
                // RFC 6749 §5.2: these say the credentials are wrong or not allowed this grant.
                // Any other error (invalid_scope, invalid_request, unsupported_grant_type) is
                // the configuration's to fix, not the client's, so it is not a 401
                let error = body.as_ref().and_then(|b| b.get("error")).and_then(Value::as_str);
                match error {
                    Some("invalid_client" | "unauthorized_client" | "invalid_grant") => Outcome::Refused,
                    other => self.unexpected(&format!(
                        "the token endpoint answered 400 with error '{}'",
                        other.unwrap_or("")
                    )),
                }
            }
            other => self.unexpected(&format!("the token endpoint answered {other}")),
        }
    }

    /// Sends the token request and reads the response: a `401` from its status alone, any other
    /// body up to [`MAX_RESPONSE_BYTES`]. Redirects are not followed: a token endpoint that
    /// redirects is misconfigured, and following it would send the credentials somewhere the
    /// configuration never named.
    async fn post(&self, client_id: &str, client_secret: &str) -> Result<Answer, String> {
        use http_body_util::BodyExt;
        // These errors quote the URL, which a log line must not show whole: its query could
        // carry a key
        let unusable = |_| "token_url cannot be connected to (an invalid host or port)".to_owned();
        let address = crate::upstream::TargetAddress::of(&self.token_url).map_err(unusable)?;
        let target = crate::upstream::Target::single(&self.token_url).map_err(unusable)?;
        let uri = r7_core::uri::parse(&self.token_url).map_err(unusable)?;
        let path = match (&uri.path, &uri.query) {
            (p, Some(q)) => format!("{}?{q}", if p.is_empty() { "/" } else { p }),
            (p, None) if p.is_empty() => "/".to_owned(),
            (p, None) => p.clone(),
        };
        let options = crate::upstream::Options {
            read_timeout: self.response_timeout,
            connect_timeout: CONNECT_TIMEOUT,
            idle_ttl: self.response_timeout,
            max_connections_per_target: 1,
            max_queue_per_target: 0,
            max_request_time: CONNECT_TIMEOUT + self.response_timeout,
            preserve_host: false,
        };
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let mut conn = target
            .connect_with(&options, deadline, crate::tls::connector())
            .await
            .map_err(|e| format!("the token endpoint could not be reached: {e:?}"))?;
        // RFC 6749 §2.3.1: id and secret are form-urlencoded before they are joined, which a
        // legacy client does not do, so they are decoded and encoded again here
        let joined: String = url::form_urlencoded::byte_serialize(client_id.as_bytes())
            .chain(std::iter::once(":"))
            .chain(url::form_urlencoded::byte_serialize(client_secret.as_bytes()))
            .collect();
        let basic = base64::engine::general_purpose::STANDARD.encode(joined.as_bytes());
        let request = hyper::Request::post(path)
            .header(http::header::HOST, address.host_header.as_str())
            .header(http::header::AUTHORIZATION, format!("{BASIC}{basic}"))
            .header(http::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(http::header::ACCEPT, "application/json")
            .body(crate::body::full(self.form.clone()))
            .map_err(|e| e.to_string())?;
        let response = conn
            .sender
            .send_request(request)
            .await
            .map_err(|e| format!("the token endpoint's response could not be read: {e}"))?;
        let status = response.status().as_u16();
        if status == 401 {
            // The status is the whole answer. The body is dropped unread with the connection,
            // so one that stalls or breaks cannot turn a refusal into a 503
            return Ok(Answer::Refused);
        }
        let mut body = response.into_body();
        let mut bytes = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| format!("the token endpoint's response could not be read: {e}"))?;
            if let Ok(data) = frame.into_data() {
                if bytes.len() + data.len() > MAX_RESPONSE_BYTES {
                    return Err(format!(
                        "the token endpoint's response is larger than {} KB",
                        MAX_RESPONSE_BYTES / 1024
                    ));
                }
                bytes.extend_from_slice(&data);
            }
        }
        Ok(Answer::Read(status, bytes))
    }

    async fn verify(&self, body: &Map<String, Value>, client_id: &str) -> Outcome {
        let Some(access_token) = body
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|t| is_compact_jws(t))
        else {
            return self.unexpected("the token endpoint's response has no access_token in JWS compact form");
        };
        match body.get("token_type").and_then(Value::as_str) {
            Some(t) if t.eq_ignore_ascii_case("Bearer") => {}
            other => {
                return self.unexpected(&format!(
                    "the token endpoint's response has token_type '{}', not Bearer",
                    other.unwrap_or("")
                ));
            }
        }
        let claims = match self.verifier.verify(access_token).await {
            Ok(claims) => claims,
            Err(Refusal::Unavailable) => {
                return self.unexpected("the signing keys could not be fetched from jwks_url");
            }
            // The client's credentials were accepted; the token is what is wrong, which is the
            // configuration's to fix (audience, issuer or keys), so this is not a 401
            Err(Refusal::Invalid) => {
                return self.unexpected(
                    "the token from the token endpoint failed verification against jwks_url, issuer and audience",
                );
            }
        };
        let username = named(&claims, "client_id")
            .or_else(|| named(&claims, "azp"))
            .unwrap_or(client_id)
            .to_owned();
        Outcome::Token(Token {
            value: Arc::from(access_token),
            issuer: claims.string("iss").map(str::to_owned),
            subject: claims.subject().to_owned(),
            username,
            use_until: use_until(claims.expires_at_millis()),
        })
    }

    /// The first unexpected answer after a load is a warning, since it is usually a
    /// configuration mistake; later ones are debug, so an outage does not flood the log.
    fn unexpected(&self, reason: &str) -> Outcome {
        if !self.warned.swap(true, Ordering::AcqRel) {
            tracing::warn!(
                "ClientCredentials at {}: {reason}; answering 503. Later failures of this filter are logged at debug.",
                self.shown_url
            );
        } else {
            tracing::debug!("ClientCredentials at {}: {reason}", self.shown_url);
        }
        Outcome::Unavailable
    }
}

/// A token another exchange has just cached, or the exchange to wait on.
enum Joined {
    Cached(Token),
    Waiting(watch::Receiver<Option<Outcome>>),
}

enum Answer {
    /// The token endpoint answered `401`
    Refused,
    /// Any other status, with its body
    Read(u16, Vec<u8>),
}

/// A claim that is non-blank text.
fn named<'c>(claims: &'c Claims, name: &str) -> Option<&'c str> {
    claims.string(name).filter(|v| !r7_config::validation::is_blank(v))
}

/// Three base64url parts: anything else could not be sent on as a header value without first
/// being checked for characters that would split it.
fn is_compact_jws(token: &str) -> bool {
    let parts: Vec<&str> = token.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
}

/// [`EXPIRY_MARGIN`] before `exp`, at most [`MAX_CACHE_DURATION`] from now; now when that is
/// already past, so the token serves the requests that waited for it and is not cached.
fn use_until(exp_millis: Option<i64>) -> Instant {
    let now = Instant::now();
    let Some(exp) = exp_millis else {
        return now;
    };
    let now_millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    let left = exp.saturating_sub(now_millis);
    let margin = i64::try_from(EXPIRY_MARGIN.as_millis()).unwrap_or(i64::MAX);
    match u64::try_from(left.saturating_sub(margin)) {
        Ok(millis) if millis > 0 => now + Duration::from_millis(millis).min(MAX_CACHE_DURATION),
        _ => now,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_need_an_id_and_a_secret() {
        let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
        assert_eq!(
            credentials(&b64("gateway:s3cret")),
            Some(("gateway".to_owned(), "s3cret".to_owned()))
        );
        assert_eq!(
            credentials(&b64("gateway:a:b")),
            Some(("gateway".to_owned(), "a:b".to_owned()))
        );
        assert_eq!(credentials(&b64(":s3cret")), None);
        assert_eq!(credentials(&b64("gateway:")), None);
        assert_eq!(credentials(&b64("gateway")), None);
        assert_eq!(credentials("not base64!"), None);
    }

    #[test]
    fn compact_jws_only() {
        assert!(is_compact_jws("a.b.c"));
        assert!(is_compact_jws("eyJ-_.x9.Zz"));
        assert!(!is_compact_jws("a.b"));
        assert!(!is_compact_jws("a..c"));
        assert!(!is_compact_jws("a.b.c.d"));
        assert!(!is_compact_jws("a.b.c\r\nX-Evil: 1"));
        assert!(!is_compact_jws("a.b=.c"));
    }

    #[test]
    fn a_token_is_used_until_thirty_seconds_before_it_expires() {
        let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64;
        let now = Instant::now();
        let until = use_until(Some(now_ms + 300_000));
        let left = until.duration_since(now);
        assert!(
            left > Duration::from_secs(268) && left <= Duration::from_secs(271),
            "{left:?}"
        );
        assert!(use_until(Some(now_ms + 20_000)) <= Instant::now());
        assert!(use_until(None) <= Instant::now());
        let far = use_until(Some(i64::MAX)).duration_since(Instant::now());
        assert!(far <= MAX_CACHE_DURATION);
    }
}
