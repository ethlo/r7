//! `JwtAuth` (Java `JwtAuthFactory`): a `Bearer` JWT from a trusted issuer, verified against that
//! issuer's JWKS, as nimbus-jose-jwt verifies it there: the same token syntax, the same
//! algorithms (RS, PS and ES, 256 to 512), the same key matching and claim checks, and the same
//! key cache (refreshed ahead of expiry, a fetch rate limited to two per 30 s, retried once).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aws_lc_rs::signature::{self, ParsedPublicKey, RsaParameters, RsaPublicKeyComponents};
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

const BEARER: &str = "Bearer ";
pub const CHALLENGE: &str = "Bearer";
pub const CHALLENGE_INVALID_TOKEN: &str = "Bearer error=\"invalid_token\"";

/// r7's key fetching policy (docs/config.md, JwtAuth): keys are refreshed in the background
/// in the last tenth of `jwks_cache_duration`; a token naming a key id the held keys lack
/// fetches them again at most twice per window; a fetch gets 2 s to connect and 5 s in all,
/// reads at most 512 KiB and follows at most 5 redirects within one scheme.
const REFRESH_AHEAD_DIVISOR: u32 = 10;
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(30);
const RATE_LIMIT_FETCHES: u32 = 2;
const FETCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const FETCH_SIZE_LIMIT: usize = 512 * 1024;
const MAX_REDIRECTS: usize = 5;
const DROP_WARNING_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Alg {
    Rs256,
    Rs384,
    Rs512,
    Ps256,
    Ps384,
    Ps512,
    Es256,
    Es384,
    Es512,
}

impl Alg {
    fn of(name: &str) -> Option<Self> {
        Some(match name {
            "RS256" => Alg::Rs256,
            "RS384" => Alg::Rs384,
            "RS512" => Alg::Rs512,
            "PS256" => Alg::Ps256,
            "PS384" => Alg::Ps384,
            "PS512" => Alg::Ps512,
            "ES256" => Alg::Es256,
            "ES384" => Alg::Es384,
            "ES512" => Alg::Es512,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Alg::Rs256 => "RS256",
            Alg::Rs384 => "RS384",
            Alg::Rs512 => "RS512",
            Alg::Ps256 => "PS256",
            Alg::Ps384 => "PS384",
            Alg::Ps512 => "PS512",
            Alg::Es256 => "ES256",
            Alg::Es384 => "ES384",
            Alg::Es512 => "ES512",
        }
    }

    fn curve(self) -> Option<Curve> {
        match self {
            Alg::Es256 => Some(Curve::P256),
            Alg::Es384 => Some(Curve::P384),
            Alg::Es512 => Some(Curve::P521),
            _ => None,
        }
    }

    fn rsa(self) -> Option<&'static RsaParameters> {
        Some(match self {
            Alg::Rs256 => &signature::RSA_PKCS1_2048_8192_SHA256,
            Alg::Rs384 => &signature::RSA_PKCS1_2048_8192_SHA384,
            Alg::Rs512 => &signature::RSA_PKCS1_2048_8192_SHA512,
            Alg::Ps256 => &signature::RSA_PSS_2048_8192_SHA256,
            Alg::Ps384 => &signature::RSA_PSS_2048_8192_SHA384,
            Alg::Ps512 => &signature::RSA_PSS_2048_8192_SHA512,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Curve {
    P256,
    P384,
    P521,
    /// secp256k1: a key nimbus reads, but no algorithm here verifies with
    P256K,
}

impl Curve {
    fn of(name: &str) -> Option<Self> {
        Some(match name {
            "P-256" => Curve::P256,
            "P-384" => Curve::P384,
            "P-521" => Curve::P521,
            "secp256k1" => Curve::P256K,
            _ => return None,
        })
    }

    fn field_bytes(self) -> usize {
        match self {
            Curve::P256 | Curve::P256K => 32,
            Curve::P384 => 48,
            Curve::P521 => 66,
        }
    }

    fn algorithm(self) -> Option<&'static signature::EcdsaVerificationAlgorithm> {
        match self {
            Curve::P256 => Some(&signature::ECDSA_P256_SHA256_FIXED),
            Curve::P384 => Some(&signature::ECDSA_P384_SHA384_FIXED),
            Curve::P521 => Some(&signature::ECDSA_P521_SHA512_FIXED),
            Curve::P256K => None,
        }
    }
}

/// A key from a JWKS, as nimbus `JWK.parse` reads it.
pub struct Jwk {
    kid: Option<String>,
    usage: Option<String>,
    alg: Option<String>,
    x5t_s256: Option<String>,
    /// `key_ops` allows `verify` (RFC 7517 section 4.3); true when the key names none
    verifies: bool,
    material: Material,
}

enum Material {
    Rsa {
        n: Vec<u8>,
        e: Vec<u8>,
    },
    Ec {
        curve: Curve,
        key: Option<ParsedPublicKey>,
    },
    /// `oct` or `OKP`: read, never used for RS, PS or ES
    Other,
}

/// A fetched key set, compared by identity to tell whether another request fetched it again.
pub struct KeySet {
    keys: Vec<Jwk>,
}

impl KeySet {
    /// RFC 7517 section 5: a key of a type r7 does not know, missing a member or out of range
    /// is ignored and the rest of the set used. A set with keys but none usable is an error.
    pub fn parse(text: &str) -> Result<Self, String> {
        // A duplicate in the set's own object refuses the set; in one key, only that key
        let Value::Object(json) = parse_marking_duplicates(text)? else {
            return Err("not a JSON object".to_owned());
        };
        if json.contains_key(DUPLICATE_MEMBER) {
            return Err("duplicate member name".to_owned());
        }
        let Some(Value::Array(entries)) = json.get("keys") else {
            return Err("Missing required \"keys\" member".to_owned());
        };
        let mut keys = Vec::new();
        let mut problems = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            let parsed = match entry {
                _ if has_duplicate(entry) => Err("duplicate member name".to_owned()),
                Value::Object(entry) => Jwk::parse(entry),
                _ => Err("not a JSON object".to_owned()),
            };
            match parsed {
                Ok(Some(key)) => keys.push(key),
                Ok(None) => {}
                Err(e) => problems.push(format!("key {index}: {e}")),
            }
        }
        if keys.is_empty() && !problems.is_empty() {
            return Err(format!("no usable key ({})", problems.join("; ")));
        }
        if !problems.is_empty() {
            tracing::warn!("JwtAuth: keys left out of the fetched set: {}", problems.join("; "));
        }
        Ok(Self { keys })
    }
}

fn optional_string(json: &Map<String, Value>, name: &str) -> Result<Option<String>, String> {
    match json.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("Unexpected type of JSON object member {name}")),
    }
}

fn required_bytes(json: &Map<String, Value>, name: &str) -> Result<Vec<u8>, String> {
    let text = optional_string(json, name)?.ok_or_else(|| format!("Missing required member {name}"))?;
    base64url(&text).ok_or_else(|| format!("Invalid Base64URL member {name}"))
}

const KEY_OPERATIONS: [&str; 8] = [
    "sign",
    "verify",
    "encrypt",
    "decrypt",
    "wrapKey",
    "unwrapKey",
    "deriveKey",
    "deriveBits",
];

impl Jwk {
    fn parse(json: &Map<String, Value>) -> Result<Option<Self>, String> {
        let kty = optional_string(json, "kty")?.ok_or_else(|| "Missing key type \"kty\" parameter".to_owned())?;
        let kid = optional_string(json, "kid")?;
        let usage = optional_string(json, "use")?;
        let alg = optional_string(json, "alg")?;
        let x5t_s256 = optional_string(json, "x5t#S256")?;
        let verifies = match json.get("key_ops") {
            None | Some(Value::Null) => true,
            Some(Value::Array(ops)) => {
                for op in ops {
                    if !op.as_str().is_some_and(|op| KEY_OPERATIONS.contains(&op)) {
                        return Err("Invalid JWK operation".to_owned());
                    }
                }
                ops.iter().any(|op| op.as_str() == Some("verify"))
            }
            Some(_) => return Err("Unexpected type of JSON object member key_ops".to_owned()),
        };
        let material = match kty.as_str() {
            "RSA" => Material::Rsa {
                n: strip_leading_zeros(required_bytes(json, "n")?),
                e: strip_leading_zeros(required_bytes(json, "e")?),
            },
            "EC" => {
                let name = optional_string(json, "crv")?.ok_or_else(|| "Missing required member crv".to_owned())?;
                let curve = Curve::of(&name).ok_or_else(|| format!("Unsupported curve: {name}"))?;
                let x = required_bytes(json, "x")?;
                let y = required_bytes(json, "y")?;
                let key = match curve.algorithm() {
                    Some(algorithm) => {
                        let point = uncompressed_point(curve, &x, &y)
                            .ok_or_else(|| format!("Invalid EC JWK: the coordinates are not on the {name} curve"))?;
                        Some(
                            ParsedPublicKey::new(algorithm, point)
                                .map_err(|_| format!("Invalid EC JWK: the coordinates are not on the {name} curve"))?,
                        )
                    }
                    None => None,
                };
                Material::Ec { curve, key }
            }
            "oct" => {
                required_bytes(json, "k")?;
                Material::Other
            }
            "OKP" => {
                optional_string(json, "crv")?.ok_or_else(|| "Missing required member crv".to_owned())?;
                required_bytes(json, "x")?;
                Material::Other
            }
            _ => return Ok(None),
        };
        Ok(Some(Self {
            kid,
            usage,
            alg,
            x5t_s256,
            verifies,
            material,
        }))
    }

    /// nimbus `JWKMatcher.forJWSHeader` for an RSA or EC algorithm
    fn matches(&self, header: &Header) -> bool {
        let type_matches = match self.material {
            Material::Rsa { .. } => header.alg.rsa().is_some(),
            Material::Ec { .. } => header.alg.curve().is_some(),
            Material::Other => false,
        };
        type_matches
            && self.verifies
            && header.kid.as_ref().is_none_or(|kid| self.kid.as_ref() == Some(kid))
            && self.usage.as_deref().is_none_or(|usage| usage == "sig")
            && self.alg.as_deref().is_none_or(|alg| alg == header.alg.name())
            && header
                .x5t_s256
                .as_ref()
                .is_none_or(|t| self.x5t_s256.as_ref() == Some(t))
    }
}

fn strip_leading_zeros(mut bytes: Vec<u8>) -> Vec<u8> {
    let zeros = bytes.iter().take_while(|b| **b == 0).count();
    bytes.drain(..zeros.min(bytes.len().saturating_sub(1)));
    bytes
}

/// SEC1 uncompressed form; a coordinate longer than the field, past its leading zeros, is no point
fn uncompressed_point(curve: Curve, x: &[u8], y: &[u8]) -> Option<Vec<u8>> {
    let size = curve.field_bytes();
    let mut point = vec![4u8];
    for coordinate in [x, y] {
        let zeros = coordinate.iter().take_while(|b| **b == 0).count();
        let digits = &coordinate[zeros..];
        if digits.len() > size {
            return None;
        }
        point.extend(std::iter::repeat_n(0, size - digits.len()));
        point.extend_from_slice(digits);
    }
    Some(point)
}

/// The JWS header fields nimbus reads before it checks a signature.
struct Header {
    alg: Alg,
    kid: Option<String>,
    x5t_s256: Option<String>,
    /// Critical parameters: none of them is understood, so no signature passes (nimbus's
    /// verifiers defer none)
    crit: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Not a valid token from a trusted issuer: `JwtAuth` answers `401` with
    /// `Bearer error="invalid_token"`
    Invalid,
    /// The issuer's keys cannot be had: `JwtAuth` answers `503`
    Unavailable,
}

/// The verified claims (`JwtClaims`): nimbus keeps `sub` as text, `aud` as a list and the
/// times as dates, so only other claims that are JSON strings read as strings.
#[derive(Debug)]
pub struct Claims {
    json: Map<String, Value>,
    subject: String,
}

impl Claims {
    pub fn string(&self, name: &str) -> Option<&str> {
        match name {
            "sub" => Some(&self.subject),
            "aud" | "exp" | "nbf" | "iat" => None,
            _ => self.json.get(name).and_then(Value::as_str),
        }
    }

    pub fn subject(&self) -> &str {
        &self.subject
    }

    /// `exp` in milliseconds since the epoch; every verified token has one
    pub fn expires_at_millis(&self) -> Option<i64> {
        epoch_millis(self.json.get("exp"))
    }
}

pub enum Verdict {
    Accepted {
        subject: String,
        username: Option<String>,
        claims: Arc<Claims>,
    },
    /// `401` with this challenge
    Unauthorized(&'static str),
    /// `503` with `Retry-After: 5`
    Unavailable,
}

/// The token checks `JwtAuth` and `ClientCredentials` share: the issuer picks the keys, then the
/// type, the algorithm, the signature and the claims, as nimbus's `DefaultJWTProcessor` runs them.
pub struct Verifier {
    issuers: HashMap<String, Arc<KeySource>>,
    audience: String,
    clock_skew_seconds: i64,
}

pub struct JwtAuth {
    verifier: Verifier,
    username_claim: String,
    pub forward_credentials: bool,
    forward: Vec<(String, String)>,
    managed: HashSet<String>,
    dropped: AtomicU64,
    last_drop_warning: Mutex<Option<Instant>>,
}

impl std::fmt::Debug for JwtAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JwtAuth")
            .field("issuers", &self.verifier.issuers.len())
            .finish_non_exhaustive()
    }
}

pub struct Settings {
    /// Each trusted issuer with the URL of its keys
    pub issuers: Vec<(String, String)>,
    pub audience: String,
    pub username_claim: String,
    pub clock_skew_seconds: i64,
    pub jwks_cache_duration: Duration,
    pub forward_credentials: bool,
    pub forward_claims_as_headers: Vec<(String, String)>,
}

pub use crate::headers::canonical_name as canonical_header_name;

impl JwtAuth {
    pub fn new(settings: Settings) -> Self {
        let cache = settings.jwks_cache_duration;
        let issuers = settings
            .issuers
            .iter()
            .map(|(issuer, url)| (issuer.clone(), Arc::new(KeySource::remote(url.clone(), cache))))
            .collect();
        Self::with_sources(settings, issuers)
    }

    /// With the given key source for each trusted issuer, in place of the settings' URLs
    pub fn with_sources(settings: Settings, issuers: HashMap<String, Arc<KeySource>>) -> Self {
        let managed = settings
            .forward_claims_as_headers
            .iter()
            .map(|(_, header)| canonical_header_name(header))
            .collect();
        Self {
            verifier: Verifier::new(issuers, settings.audience, settings.clock_skew_seconds),
            username_claim: settings.username_claim,
            forward_credentials: settings.forward_credentials,
            forward: settings.forward_claims_as_headers,
            managed,
            dropped: AtomicU64::new(0),
            last_drop_warning: Mutex::new(None),
        }
    }

    /// The client request stage, given every `Authorization` value of the request
    pub async fn check(&self, authorization: &[&str]) -> Verdict {
        let [value] = authorization else {
            return Verdict::Unauthorized(CHALLENGE);
        };
        let Some(prefix) = value.get(..BEARER.len()) else {
            return Verdict::Unauthorized(CHALLENGE);
        };
        if !prefix.eq_ignore_ascii_case(BEARER) {
            return Verdict::Unauthorized(CHALLENGE);
        }
        let token = java_trim(&value[BEARER.len()..]);
        match self.verifier.verify(token).await {
            Ok(claims) => {
                let username = claims
                    .string(&self.username_claim)
                    .filter(|name| !r7_config::validation::is_blank(name))
                    .map(str::to_owned);
                Verdict::Accepted {
                    subject: claims.subject.clone(),
                    username,
                    claims: Arc::new(claims),
                }
            }
            Err(Refusal::Invalid) => Verdict::Unauthorized(CHALLENGE_INVALID_TOKEN),
            Err(Refusal::Unavailable) => Verdict::Unavailable,
        }
    }
}

impl Verifier {
    pub fn new(issuers: HashMap<String, Arc<KeySource>>, audience: String, clock_skew_seconds: i64) -> Self {
        Self {
            issuers,
            audience,
            clock_skew_seconds,
        }
    }

    /// The claims of `token`, once it passed every check
    pub async fn verify(&self, token: &str) -> Result<Claims, Refusal> {
        // SignedJWT.parse, then the issuer picks the keys, before anything is verified
        let parsed = Parsed::of(token).ok_or(Refusal::Invalid)?;
        let issuer = match parsed.claims.get("iss") {
            Some(Value::String(issuer)) => issuer.as_str(),
            _ => return Err(Refusal::Invalid),
        };
        let source = self.issuers.get(issuer).ok_or(Refusal::Invalid)?;
        // DefaultJWTProcessor: the type, then the algorithm, then the keys, the signature and
        // last the claims
        if let Some(typ) = &parsed.typ
            && !["JWT", "at+jwt", "application/at+jwt"]
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(typ))
        {
            return Err(Refusal::Invalid);
        }
        let header = parsed.header.as_ref().ok_or(Refusal::Invalid)?;
        let keys = source.keys_for(header).await.map_err(|_| Refusal::Unavailable)?;
        if !verified(header, &keys, parsed.signing_input.as_bytes(), &parsed.signature) {
            return Err(Refusal::Invalid);
        }
        // The time is read now, after the keys: a fetch that took a while must not stretch exp
        self.claims_pass(&parsed.claims, issuer, now_millis())?;
        // The claims verifier asks only that the names be present: "exp": null would never
        // expire, and "sub": null names nobody
        let subject = match parsed.claims.get("sub") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => java_number_text(n),
            _ => return Err(Refusal::Invalid),
        };
        if matches!(parsed.claims.get("exp"), None | Some(Value::Null)) {
            return Err(Refusal::Invalid);
        }
        Ok(Claims {
            json: parsed.claims,
            subject,
        })
    }

    /// nimbus `DefaultJWTClaimsVerifier`: the audience, `exp` and `sub` present, the exact
    /// issuer, and the time window
    fn claims_pass(&self, claims: &Map<String, Value>, issuer: &str, now_ms: i64) -> Result<(), Refusal> {
        let audience: Vec<&str> = match claims.get("aud") {
            Some(Value::String(one)) => vec![one.as_str()],
            Some(Value::Array(all)) => all.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        if !audience.contains(&self.audience.as_str()) {
            return Err(Refusal::Invalid);
        }
        if !claims.contains_key("exp") || !claims.contains_key("sub") {
            return Err(Refusal::Invalid);
        }
        if claims.get("iss").and_then(Value::as_str) != Some(issuer) {
            return Err(Refusal::Invalid);
        }
        let skew_ms = self.clock_skew_seconds.saturating_mul(1000);
        if let Some(exp) = epoch_millis(claims.get("exp"))
            && exp.saturating_add(skew_ms) <= now_ms
        {
            return Err(Refusal::Invalid);
        }
        if let Some(nbf) = epoch_millis(claims.get("nbf"))
            && nbf.saturating_sub(skew_ms) >= now_ms
        {
            return Err(Refusal::Invalid);
        }
        Ok(())
    }
}

impl JwtAuth {
    /// The upstream request stage: every spelling of a forwarded header is removed, then each
    /// listed claim that is a string is set, unless it cannot be a header value
    pub fn on_upstream_request(&self, headers: &mut crate::headers::Headers, claims: Option<&Claims>) {
        if self.forward.is_empty() {
            return;
        }
        headers.retain(|name| !self.managed.contains(&canonical_header_name(name)));
        let Some(claims) = claims else {
            return;
        };
        for (claim, header) in &self.forward {
            if let Some(value) = claims.string(claim) {
                if is_header_value(value) {
                    headers.set(header, value);
                } else {
                    self.dropped(claim, header);
                }
            }
        }
    }

    /// Says that a claim was left out, by name only, at most once a minute per filter
    fn dropped(&self, claim: &str, header: &str) {
        let total = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
        let now = Instant::now();
        let Ok(mut last) = self.last_drop_warning.lock() else {
            return;
        };
        if last.is_none_or(|at| now.duration_since(at) >= DROP_WARNING_INTERVAL) {
            *last = Some(now);
            tracing::warn!(
                "JwtAuth left claim '{claim}' out of header {header}: its value holds a character beyond ISO-8859-1 or a control character. {total} claim value(s) left out so far."
            );
        }
    }
}

/// Java `TextValues.isStorable` and no control character
fn is_header_value(value: &str) -> bool {
    value.chars().all(|c| (c as u32) <= 0xFF && c >= ' ' && c != '\u{7f}')
}

/// Java `String.trim`: every char up to U+0020 off both ends
fn java_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c <= ' ')
}

/// `String.valueOf` of the number Gson read (`ToNumberPolicy.LONG_OR_DOUBLE`): a long as
/// written, a double as `Double.toString` writes it
fn java_number_text(number: &Number) -> String {
    match number.as_i64() {
        Some(i) => i.to_string(),
        None => java_double_text(number.as_f64().unwrap_or(0.0)),
    }
}

/// `Double.toString`: the shortest digits that read back as the same double (as Rust's), in
/// plain notation from 10^-3 up to 10^7 and computerized scientific notation outside it, with
/// at least one digit after the point either way (`1.0`, `1.5`, `1.0E7`, `1.5E-4`)
fn java_double_text(f: f64) -> String {
    let magnitude = f.abs();
    if f == 0.0 || (1e-3..1e7).contains(&magnitude) {
        let plain = format!("{f}");
        return if plain.contains('.') {
            plain
        } else {
            format!("{plain}.0")
        };
    }
    let scientific = format!("{f:e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let mantissa = if mantissa.contains('.') {
        mantissa.to_owned()
    } else {
        format!("{mantissa}.0")
    };
    format!("{mantissa}E{exponent}")
}

/// A NumericDate in milliseconds. One too far off for that is the furthest there is on its side
/// of now, and never wraps around to the other: a time long past must not become a future one.
fn epoch_millis(value: Option<&Value>) -> Option<i64> {
    let Some(Value::Number(n)) = value else {
        return None;
    };
    let seconds = match n.as_i64() {
        Some(i) => i,
        None => n.as_f64().map_or(0, |f| f as i64),
    };
    Some(seconds.saturating_mul(1000))
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Whether one of the matching keys verifies the signature. A key that cannot verify this
/// algorithm (an EC key on another curve, one whose point did not load) is passed over, so a
/// token without `kid` still finds its key among several.
fn verified(header: &Header, keys: &[Arc<KeySet>], input: &[u8], signature: &[u8]) -> bool {
    if header.crit {
        return false;
    }
    for set in keys {
        for key in set.keys.iter().filter(|k| k.matches(header)) {
            match &key.material {
                Material::Rsa { n, e } => {
                    let Some(params) = header.alg.rsa() else {
                        return false;
                    };
                    if (RsaPublicKeyComponents { n, e })
                        .verify(params, input, signature)
                        .is_ok()
                    {
                        return true;
                    }
                }
                Material::Ec { curve, key } => {
                    let Some(key) = key.as_ref().filter(|_| header.alg.curve() == Some(*curve)) else {
                        continue;
                    };
                    if signature.len() == 2 * curve.field_bytes() && key.verify_sig(input, signature).is_ok() {
                        return true;
                    }
                }
                Material::Other => {}
            }
        }
    }
    false
}

/// A compact JWS, read as `SignedJWT.parse` and `getJWTClaimsSet` read it.
struct Parsed {
    /// `None` for an algorithm outside RS, PS and ES: the processor finds no key for it
    header: Option<Header>,
    typ: Option<String>,
    claims: Map<String, Value>,
    signing_input: String,
    signature: Vec<u8>,
}

impl Parsed {
    fn of(token: &str) -> Option<Self> {
        let mut parts = token.split('.');
        let (Some(head), Some(body), Some(sig), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
            return None;
        };
        let Value::Object(header) = parse_json(std::str::from_utf8(&base64url(head)?).ok()?).ok()? else {
            return None;
        };
        let alg = match header.get("alg") {
            Some(Value::String(alg)) => alg.clone(),
            _ => return None,
        };
        // "none" is a plain JWT, and a JWE algorithm makes an encrypted one: neither is a JWS
        if alg == "none" || is_jwe_algorithm(&alg) {
            return None;
        }
        let typ = optional_string(&header, "typ").ok()?;
        let kid = optional_string(&header, "kid").ok()?;
        let x5t_s256 = optional_string(&header, "x5t#S256").ok()?;
        let crit = match header.get("crit") {
            None | Some(Value::Null) => false,
            Some(Value::Array(names)) if names.iter().all(Value::is_string) => true,
            Some(_) => return None,
        };
        // A JWT never has an unencoded payload (RFC 7797 section 7): b64 may only say true
        if !matches!(header.get("b64"), None | Some(Value::Null) | Some(Value::Bool(true))) {
            return None;
        }
        let Value::Object(claims) = parse_json(std::str::from_utf8(&base64url(body)?).ok()?).ok()? else {
            return None;
        };
        if !registered_claims_typed(&claims) {
            return None;
        }
        Some(Self {
            header: Alg::of(&alg).map(|alg| Header {
                alg,
                kid,
                x5t_s256,
                crit,
            }),
            typ,
            claims,
            signing_input: format!("{head}.{body}"),
            signature: base64url(sig)?,
        })
    }
}

fn is_jwe_algorithm(alg: &str) -> bool {
    matches!(
        alg,
        "RSA1_5"
            | "RSA-OAEP"
            | "RSA-OAEP-256"
            | "RSA-OAEP-384"
            | "RSA-OAEP-512"
            | "A128KW"
            | "A192KW"
            | "A256KW"
            | "dir"
            | "ECDH-ES"
            | "ECDH-ES+A128KW"
            | "ECDH-ES+A192KW"
            | "ECDH-ES+A256KW"
            | "ECDH-1PU"
            | "ECDH-1PU+A128KW"
            | "ECDH-1PU+A192KW"
            | "ECDH-1PU+A256KW"
            | "A128GCMKW"
            | "A192GCMKW"
            | "A256GCMKW"
            | "PBES2-HS256+A128KW"
            | "PBES2-HS384+A192KW"
            | "PBES2-HS512+A256KW"
    )
}

/// `JWTClaimsSet.parse`: the registered claims must have their types
fn registered_claims_typed(claims: &Map<String, Value>) -> bool {
    claims.iter().all(|(name, value)| match name.as_str() {
        "iss" | "jti" => matches!(value, Value::String(_) | Value::Null),
        "sub" => matches!(value, Value::String(_) | Value::Number(_) | Value::Null),
        "aud" => match value {
            Value::String(_) | Value::Null => true,
            Value::Array(all) => all.iter().all(Value::is_string),
            _ => false,
        },
        "exp" | "nbf" | "iat" => matches!(value, Value::Number(_) | Value::Null),
        _ => true,
    })
}

/// Base64URL, padding optional
fn base64url(text: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
    const ENGINE: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    ENGINE.decode(text).ok()
}

/// JSON as Gson reads it for nimbus: a member named twice is an error, at any depth
/// JSON whose objects with a member name twice carry [`DUPLICATE_MEMBER`], so the caller
/// decides how much a duplicate refuses: a whole token, or one key of a set.
fn parse_marking_duplicates(text: &str) -> Result<Value, String> {
    struct Strict(Value);
    impl<'de> Deserialize<'de> for Strict {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_any(StrictVisitor).map(Strict)
        }
    }
    struct StrictVisitor;
    impl<'de> Visitor<'de> for StrictVisitor {
        type Value = Value;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("JSON")
        }
        fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
            Ok(Value::Bool(v))
        }
        fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
            Ok(Value::from(v))
        }
        fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
            Ok(Value::from(v))
        }
        fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
            Ok(Number::from_f64(v).map_or(Value::Null, Value::Number))
        }
        fn visit_str<E>(self, v: &str) -> Result<Value, E> {
            Ok(Value::String(v.to_owned()))
        }
        fn visit_string<E>(self, v: String) -> Result<Value, E> {
            Ok(Value::String(v))
        }
        fn visit_unit<E>(self) -> Result<Value, E> {
            Ok(Value::Null)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
            let mut all = Vec::new();
            while let Some(Strict(v)) = seq.next_element()? {
                all.push(v);
            }
            Ok(Value::Array(all))
        }
        fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Value, A::Error> {
            let mut map = Map::new();
            while let Some(key) = access.next_key::<String>()? {
                let Strict(value) = access.next_value()?;
                if map.insert(key, value).is_some() {
                    map.insert(DUPLICATE_MEMBER.to_owned(), Value::Null);
                }
            }
            Ok(Value::Object(map))
        }
    }
    serde_json::from_str::<Strict>(text)
        .map(|s| s.0)
        .map_err(|e| e.to_string())
}

/// Marks an object in which a member name came twice (RFC 7515 §5.2, RFC 7517 §4): such an
/// object is refused, never read with one of its values picked
const DUPLICATE_MEMBER: &str = "\u{0}r7: duplicate member";

/// Whether a duplicate member name is anywhere in `value`.
fn has_duplicate(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.contains_key(DUPLICATE_MEMBER) || map.values().any(has_duplicate),
        Value::Array(all) => all.iter().any(has_duplicate),
        _ => false,
    }
}

/// JSON with no member name twice in any object.
fn parse_json(text: &str) -> Result<Value, String> {
    let value = parse_marking_duplicates(text)?;
    if has_duplicate(&value) {
        return Err("duplicate member name".to_owned());
    }
    Ok(value)
}

/// The keys could not be had
#[derive(Debug)]
pub struct Unavailable;

type FetchFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;
type Fetcher = Arc<dyn Fn() -> FetchFuture + Send + Sync>;

#[derive(Clone)]
struct Cached {
    keys: Arc<KeySet>,
    expires: Instant,
}

/// One issuer's keys: cached for `jwks_cache_duration`, refreshed in the background before
/// they expire, fetched again (rate limited) for a key id they lack.
pub struct KeySource {
    fetch: Fetcher,
    ttl: Duration,
    refresh_ahead: Duration,
    cache: Mutex<Option<Cached>>,
    loading: tokio::sync::Mutex<()>,
    /// The end of the open rate-limit window, and the fetches it still allows
    rate: Mutex<(Option<Instant>, u32)>,
    refreshing: AtomicBool,
}

/// Which cached keys a load replaces: none (load only when nothing is cached), or these
enum Replacing {
    Nothing,
    These(Arc<KeySet>),
}

impl KeySource {
    pub fn remote(url: String, ttl: Duration) -> Self {
        let url = Arc::new(url);
        Self::with_fetcher(
            Arc::new(move || {
                let url = url.clone();
                Box::pin(async move { fetch(&url).await })
            }),
            ttl,
        )
    }

    pub fn with_fetcher(fetch: Fetcher, ttl: Duration) -> Self {
        Self {
            fetch,
            ttl,
            refresh_ahead: (ttl / REFRESH_AHEAD_DIVISOR).max(Duration::from_millis(1)),
            cache: Mutex::new(None),
            loading: tokio::sync::Mutex::new(()),
            rate: Mutex::new((None, 0)),
            refreshing: AtomicBool::new(false),
        }
    }

    fn cached(&self) -> Option<Cached> {
        self.cache.lock().ok().and_then(|c| c.clone())
    }

    /// The keys that may verify a token with this header: those held, or for a key none of
    /// them matches, the keys fetched again; a failed or refused fetch then gives none.
    async fn keys_for(self: &Arc<Self>, header: &Header) -> Result<Vec<Arc<KeySet>>, Unavailable> {
        let held = self.held().await?;
        if held.keys.iter().any(|k| k.matches(header)) {
            return Ok(vec![held]);
        }
        match self.load(Replacing::These(held), Instant::now()).await {
            Ok(fresh) => Ok(vec![fresh]),
            Err(Unavailable) => Ok(Vec::new()),
        }
    }

    /// The cached keys, loaded when there are none or they expired, with a background refresh
    /// shortly before they do
    pub async fn held(self: &Arc<Self>) -> Result<Arc<KeySet>, Unavailable> {
        let now = Instant::now();
        match self.cached() {
            None => self.load(Replacing::Nothing, now).await,
            Some(cached) if now > cached.expires => self.load(Replacing::These(cached.keys), now).await,
            Some(cached) => {
                if now + self.refresh_ahead > cached.expires && !self.refreshing.swap(true, Ordering::AcqRel) {
                    let source = self.clone();
                    let keys = cached.keys.clone();
                    tokio::spawn(async move {
                        let _ = source.load(Replacing::These(keys), Instant::now()).await;
                        source.refreshing.store(false, Ordering::Release);
                    });
                }
                Ok(cached.keys)
            }
        }
    }

    /// One load at a time; a request that waited finds what the other loaded
    async fn load(&self, replacing: Replacing, now: Instant) -> Result<Arc<KeySet>, Unavailable> {
        let _guard = match self.loading.try_lock() {
            Ok(guard) => guard,
            // A fetch takes at most FETCH_TIMEOUT per hop; waiting longer helps no one
            Err(_) => tokio::time::timeout(FETCH_TIMEOUT, self.loading.lock())
                .await
                .map_err(|_| Unavailable)?,
        };
        if let Some(cached) = self.cached() {
            let stale = match &replacing {
                Replacing::Nothing => false,
                Replacing::These(keys) => Arc::ptr_eq(keys, &cached.keys),
            };
            if !stale {
                return if now <= cached.expires {
                    Ok(cached.keys)
                } else {
                    Err(Unavailable)
                };
            }
        }
        if !self.rate_permits(Instant::now()) {
            return Err(Unavailable);
        }
        let keys = match self.fetch_once().await {
            Ok(set) => Arc::new(set),
            Err(e) => {
                tracing::warn!("JwtAuth: keys not fetched: {e}");
                return Err(Unavailable);
            }
        };
        if let Ok(mut cache) = self.cache.lock() {
            *cache = Some(Cached {
                keys: keys.clone(),
                expires: now + self.ttl,
            });
        }
        Ok(keys)
    }

    async fn fetch_once(&self) -> Result<KeySet, String> {
        let text = (self.fetch)().await?;
        KeySet::parse(&text)
    }

    fn rate_permits(&self, now: Instant) -> bool {
        let Ok(mut rate) = self.rate.lock() else {
            return false;
        };
        match rate.0 {
            Some(closes) if now < closes => {
                if rate.1 == 0 {
                    return false;
                }
                rate.1 -= 1;
                true
            }
            _ => {
                *rate = (Some(now + RATE_LIMIT_WINDOW), RATE_LIMIT_FETCHES - 1);
                true
            }
        }
    }
}

/// A GET for the key set: a 2xx status, redirects followed within the same scheme, the limits
/// above.
async fn fetch(url: &str) -> Result<String, String> {
    tokio::time::timeout(FETCH_TIMEOUT, fetch_following(url))
        .await
        .map_err(|_| "timed out".to_owned())?
}

async fn fetch_following(url: &str) -> Result<String, String> {
    use http_body_util::BodyExt;
    let mut url = url.to_owned();
    for _ in 0..=MAX_REDIRECTS {
        let address = crate::upstream::TargetAddress::of(&url)?;
        let target = crate::upstream::Target::single(&url)?;
        let uri = r7_core::uri::parse(&url)?;
        let path = match (&uri.path, &uri.query) {
            (p, Some(q)) => format!("{}?{q}", if p.is_empty() { "/" } else { p }),
            (p, None) if p.is_empty() => "/".to_owned(),
            (p, None) => p.clone(),
        };
        let options = crate::upstream::Options {
            read_timeout: FETCH_TIMEOUT,
            connect_timeout: FETCH_CONNECT_TIMEOUT,
            idle_ttl: FETCH_TIMEOUT,
            max_connections_per_target: 1,
            max_queue_per_target: 0,
            max_request_time: FETCH_TIMEOUT,
            preserve_host: false,
        };
        let deadline = Instant::now() + FETCH_CONNECT_TIMEOUT;
        let mut conn = target
            .connect_with(&options, deadline, crate::tls::connector())
            .await
            .map_err(|e| format!("{e:?}"))?;
        let request = hyper::Request::get(path)
            .header(http::header::HOST, address.host_header.as_str())
            .header(http::header::ACCEPT, "application/json, application/jwk-set+json")
            .body(crate::body::empty())
            .map_err(|e| e.to_string())?;
        let response = conn.sender.send_request(request).await.map_err(|e| e.to_string())?;
        let status = response.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308)
            && let Some(location) = response
                .headers()
                .get(http::header::LOCATION)
                .and_then(|l| l.to_str().ok())
        {
            let next = resolve(&url, location, address.secure)?;
            url = next;
            continue;
        }
        if !(200..=299).contains(&status) {
            return Err(format!("HTTP {status}"));
        }
        let mut body = response.into_body();
        let mut bytes = Vec::new();
        loop {
            match body.frame().await {
                None => break,
                Some(Err(e)) => return Err(e.to_string()),
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        bytes.extend_from_slice(&data);
                        if bytes.len() > FETCH_SIZE_LIMIT {
                            return Err(format!("larger than {FETCH_SIZE_LIMIT} bytes"));
                        }
                    }
                }
            }
        }
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }
    Err("too many redirects".to_owned())
}

/// A redirect's next URL: `Location` resolved against the current URL (RFC 3986), followed only
/// from `https` to `https`. A plain `http` key URL, allowed for a loopback host only, follows no
/// redirect, since one could lead off the host in cleartext.
fn resolve(current: &str, location: &str, secure: bool) -> Result<String, String> {
    if !secure {
        return Err(format!("redirect to {location} from a plain http key URL not followed"));
    }
    let next = url::Url::parse(current)
        .and_then(|base| base.join(location))
        .map_err(|e| format!("redirect to {location}: {e}"))?;
    if next.scheme() != "https" {
        return Err("redirect to another scheme not followed".to_owned());
    }
    Ok(next.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `compat/vectors/signed-tokens.json`
    #[test]
    fn signed_tokens_of_wycheproof() {
        use base64::Engine;
        let vectors: Value =
            serde_json::from_str(include_str!("../../../../compat/vectors/signed-tokens.json")).expect("vectors");
        // The vectors sign plain text, and a token of r7's holds claims: these are read in its place
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("{}");
        let accepted = |keys: &Arc<KeySet>, parts: &[&str]| {
            let [head, body, signature] = parts[..] else {
                return Parsed::of(&parts.join(".")).is_some();
            };
            let Some(parsed) = Parsed::of(&format!("{head}.{claims}.{signature}")) else {
                return false;
            };
            let input = format!("{head}.{body}");
            base64url(body).is_some()
                && parsed
                    .header
                    .is_some_and(|h| verified(&h, std::slice::from_ref(keys), input.as_bytes(), &parsed.signature))
        };
        let (mut valid, mut wrong) = (0, Vec::new());
        for group in vectors["groups"].as_array().expect("groups") {
            assert!(
                group["keys"].as_array().is_some_and(|keys| !keys.is_empty()),
                "{}: no keys",
                group["comment"]
            );
            let keys = serde_json::json!({ "keys": group["keys"] }).to_string();
            let keys = KeySet::parse(&keys).map(Arc::new);
            for test in group["tests"].as_array().expect("tests") {
                let parts: Vec<&str> = test["parts"]
                    .as_array()
                    .expect("parts")
                    .iter()
                    .map(|part| part.as_str().expect("a part"))
                    .collect();
                let accepted = keys.as_ref().is_ok_and(|keys| accepted(keys, &parts));
                valid += usize::from(accepted);
                let expected = test["valid"].as_bool().expect("valid") != test["differs"].is_string();
                if accepted != expected {
                    wrong.push(format!(
                        "{} ({}, {}): accepted {accepted}",
                        test["id"], group["comment"], test["comment"]
                    ));
                }
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
        assert!(valid > 20, "only {valid} accepted: the keys are not read");
    }

    #[test]
    fn redirects_resolve_relative_references_and_stay_on_https() {
        let base = "https://auth.example.com/realms/tenant-a/certs";
        assert_eq!(
            resolve(base, "keys", true).unwrap(),
            "https://auth.example.com/realms/tenant-a/keys"
        );
        assert_eq!(
            resolve(base, "../keys", true).unwrap(),
            "https://auth.example.com/realms/keys"
        );
        assert_eq!(
            resolve(base, "//keys.example.com/k", true).unwrap(),
            "https://keys.example.com/k"
        );
        assert_eq!(resolve(base, "/k?v=2", true).unwrap(), "https://auth.example.com/k?v=2");
        assert!(resolve(base, "http://auth.example.com/k", true).is_err());
        assert!(resolve("http://127.0.0.1:8080/certs", "/keys", false).is_err());
    }

    #[test]
    fn a_key_whose_operations_leave_out_verify_matches_nothing() {
        let set = KeySet::parse(r#"{"keys":[{"kty":"oct","k":"AQ","key_ops":["encrypt"]}]}"#).unwrap();
        assert!(!set.keys[0].verifies);
        let set = KeySet::parse(r#"{"keys":[{"kty":"oct","k":"AQ","key_ops":["sign","verify"]}]}"#).unwrap();
        assert!(set.keys[0].verifies);
    }

    #[test]
    fn base64url_reads_with_and_without_padding() {
        assert_eq!(base64url("YWI").unwrap(), b"ab");
        assert_eq!(base64url("YWI=").unwrap(), b"ab");
        assert_eq!(base64url("-_8").unwrap(), [0xfb, 0xff]);
        assert!(base64url("a+b").is_none());
        assert!(base64url("Y").is_none());
    }

    #[test]
    fn a_member_named_twice_is_refused_at_any_depth() {
        assert!(parse_json(r#"{"a":1,"a":2}"#).is_err());
        assert!(parse_json(r#"{"a":{"b":1,"b":1}}"#).is_err());
        assert!(parse_json(r#"{"a":[{"b":1},{"b":1}]}"#).is_ok());
    }

    #[test]
    fn registered_claims_must_have_their_types() {
        let ok = |s: &str| match parse_json(s).unwrap() {
            Value::Object(m) => registered_claims_typed(&m),
            _ => false,
        };
        assert!(ok(r#"{"sub":42,"aud":["a"],"exp":1.5}"#));
        assert!(!ok(r#"{"sub":true}"#));
        assert!(!ok(r#"{"aud":[1]}"#));
        assert!(!ok(r#"{"exp":"1"}"#));
        assert!(!ok(r#"{"iss":1}"#));
    }

    #[test]
    fn rate_limit_allows_two_fetches_per_window() {
        let source = KeySource::with_fetcher(
            Arc::new(|| Box::pin(async { Ok(String::new()) })),
            Duration::from_secs(300),
        );
        let now = Instant::now();
        assert!(source.rate_permits(now));
        assert!(source.rate_permits(now + Duration::from_secs(1)));
        assert!(!source.rate_permits(now + Duration::from_secs(2)));
        assert!(source.rate_permits(now + RATE_LIMIT_WINDOW));
    }

    #[test]
    fn unusable_keys_are_skipped_and_a_set_of_only_unusable_ones_is_refused() {
        assert_eq!(KeySet::parse(r#"{"keys":[{"kty":"XYZ"}]}"#).unwrap().keys.len(), 0);
        assert!(KeySet::parse(r#"{"keys":[{"kty":"RSA","n":"AQAB"}]}"#).is_err());
        assert!(KeySet::parse(r#"{"keys":[{"kty":"EC","crv":"P-256","x":"AQ","y":"AQ"}]}"#).is_err());
        assert!(KeySet::parse(r#"{"keys":[{"kty":"RSA","n":"AQAB","e":"AQAB","key_ops":["fly"]}]}"#).is_err());
        assert!(KeySet::parse(r#"{"nokeys":[]}"#).is_err());
        let mixed = r#"{"keys":[{"kty":"RSA","n":"AQAB"},{"kty":"oct","k":"AQ"},"x"]}"#;
        assert_eq!(KeySet::parse(mixed).unwrap().keys.len(), 1, "the usable key is kept");
    }

    #[test]
    fn a_duplicate_member_refuses_its_key_or_the_set_it_is_in() {
        let one_bad = r#"{"keys":[{"kty":"oct","k":"AQ"},{"kty":"oct","k":"AQ","kid":"a","kid":"b"}]}"#;
        assert_eq!(
            KeySet::parse(one_bad).unwrap().keys.len(),
            1,
            "only the key with the duplicate goes"
        );
        let deep = r#"{"keys":[{"kty":"oct","k":"AQ","x5c":[{"a":1,"a":1}]}]}"#;
        assert!(KeySet::parse(deep).is_err(), "nested in the only key");
        assert!(KeySet::parse(r#"{"keys":[{"kty":"oct","k":"AQ"}],"keys":[]}"#).is_err());
        assert!(
            parse_json(r#"{"\u0000r7: duplicate member":1}"#).is_err(),
            "the mark itself refuses"
        );
    }
}
