//! JwtAuth against keys generated here: the cases Java's `JwtAuthFactoryTest` covers, and the
//! key cache's rules. No token or key is kept in the repository.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::PublicKeyComponents;
use aws_lc_rs::signature::{self, EcdsaKeyPair, KeyPair, RsaKeyPair};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use r7_server::headers::Headers;
use r7_server::jwt::{CHALLENGE, CHALLENGE_INVALID_TOKEN, JwtAuth, KeySource, Settings, Verdict};
use serde_json::json;

const ISSUER: &str = "https://auth.example.com/realms/tenant-a";
const OTHER_ISSUER: &str = "https://auth.example.com/realms/tenant-b";
const AUDIENCE: &str = "billing";

struct Keys {
    rsa: RsaKeyPair,
    ec: EcdsaKeyPair,
}

fn keys() -> &'static Keys {
    static KEYS: std::sync::OnceLock<Keys> = std::sync::OnceLock::new();
    KEYS.get_or_init(|| Keys {
        rsa: RsaKeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap(),
        ec: EcdsaKeyPair::generate(&signature::ECDSA_P521_SHA512_FIXED_SIGNING).unwrap(),
    })
}

fn jwks(rsa_kid: &str) -> String {
    let rsa = PublicKeyComponents::<Vec<u8>>::from(keys().rsa.public_key());
    let point = keys().ec.public_key().as_ref();
    let half = (point.len() - 1) / 2;
    json!({"keys": [
        {"kty": "RSA", "kid": rsa_kid, "use": "sig", "n": B64.encode(&rsa.n), "e": B64.encode(&rsa.e)},
        {"kty": "EC", "kid": "e1", "crv": "P-521", "x": B64.encode(&point[1..=half]), "y": B64.encode(&point[half + 1..])},
        {"kty": "OKP", "crv": "Ed25519", "x": "AQ"},
        {"kty": "unknown-type"}
    ]})
    .to_string()
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

fn claims() -> serde_json::Value {
    json!({"iss": ISSUER, "aud": AUDIENCE, "sub": "6f1c2d3e", "exp": now() + 60})
}

fn sign(header: serde_json::Value, payload: &str) -> String {
    let input = format!("{}.{}", B64.encode(header.to_string()), B64.encode(payload));
    let rng = SystemRandom::new();
    let signature = match header["alg"].as_str().unwrap() {
        "ES512" => keys().ec.sign(&rng, input.as_bytes()).unwrap().as_ref().to_vec(),
        alg => {
            let padding: &dyn signature::RsaEncoding = match alg {
                "PS256" => &signature::RSA_PSS_SHA256,
                _ => &signature::RSA_PKCS1_SHA256,
            };
            let mut out = vec![0; keys().rsa.public_modulus_len()];
            keys().rsa.sign(padding, &rng, input.as_bytes(), &mut out).unwrap();
            out
        }
    };
    format!("{input}.{}", B64.encode(signature))
}

fn token(claims: serde_json::Value) -> String {
    sign(json!({"alg": "RS256", "kid": "k1", "typ": "JWT"}), &claims.to_string())
}

struct Fixture {
    auth: JwtAuth,
    fetches: Arc<AtomicUsize>,
}

fn fixture_with(answers: Vec<Result<String, String>>, forward: Vec<(&str, &str)>) -> Fixture {
    let fetches = Arc::new(AtomicUsize::new(0));
    let counted = fetches.clone();
    let answers = Arc::new(answers);
    let source = KeySource::with_fetcher(
        Arc::new(move || {
            let n = counted.fetch_add(1, Ordering::SeqCst);
            let answer = answers[n.min(answers.len() - 1)].clone();
            Box::pin(async move { answer })
        }),
        Duration::from_secs(300),
    );
    let settings = Settings {
        issuers: vec![(ISSUER.to_owned(), "https://auth.example.com/keys".to_owned())],
        audience: AUDIENCE.to_owned(),
        username_claim: "preferred_username".to_owned(),
        clock_skew_seconds: 60,
        jwks_cache_duration: Duration::from_secs(300),
        forward_credentials: false,
        forward_claims_as_headers: forward.into_iter().map(|(c, h)| (c.to_owned(), h.to_owned())).collect(),
    };
    let issuers = HashMap::from([(ISSUER.to_owned(), Arc::new(source))]);
    Fixture {
        auth: JwtAuth::with_sources(settings, issuers),
        fetches,
    }
}

fn fixture() -> Fixture {
    fixture_with(vec![Ok(jwks("k1"))], Vec::new())
}

async fn verdict(auth: &JwtAuth, token: &str) -> Verdict {
    auth.check(&[&format!("Bearer {token}")]).await
}

async fn assert_invalid(token: &str) {
    match verdict(&fixture().auth, token).await {
        Verdict::Unauthorized(challenge) => assert_eq!(challenge, CHALLENGE_INVALID_TOKEN),
        _ => panic!("accepted or unavailable"),
    }
}

#[tokio::test]
async fn a_valid_token_sets_the_subject_and_username() {
    let mut c = claims();
    c["preferred_username"] = json!("alice");
    match verdict(&fixture().auth, &token(c)).await {
        Verdict::Accepted { subject, username, .. } => {
            assert_eq!(subject, "6f1c2d3e");
            assert_eq!(username.as_deref(), Some("alice"));
        }
        _ => panic!("refused"),
    }
}

#[tokio::test]
async fn es512_and_ps256_verify() {
    for header in [
        json!({"alg": "ES512", "kid": "e1"}),
        json!({"alg": "PS256", "kid": "k1", "typ": "at+JWT"}),
    ] {
        let t = sign(header, &claims().to_string());
        assert!(matches!(verdict(&fixture().auth, &t).await, Verdict::Accepted { .. }));
    }
}

#[tokio::test]
async fn a_subject_that_is_a_number_is_a_whole_one() {
    let with_subject = async |sub: &str| {
        let payload = claims()
            .to_string()
            .replacen("\"sub\":\"6f1c2d3e\"", &format!("\"sub\":{sub}"), 1);
        assert!(payload.contains(&format!("\"sub\":{sub}")), "{payload}");
        verdict(&fixture().auth, &sign(json!({"alg": "RS256", "kid": "k1"}), &payload)).await
    };
    for sub in ["42", "-1", "18446744073709551615"] {
        match with_subject(sub).await {
            Verdict::Accepted { subject, .. } => assert_eq!(subject, sub),
            _ => panic!("refused {sub}"),
        }
    }
    // A fraction or an exponent could be written in more than one way
    for sub in ["1.5", "100.0", "1e7", "18446744073709551616"] {
        assert!(matches!(with_subject(sub).await, Verdict::Unauthorized(_)), "{sub}");
    }
}

#[tokio::test]
async fn a_token_without_kid_finds_its_key_past_an_ec_key_on_another_curve() {
    let p256 = EcdsaKeyPair::generate(&signature::ECDSA_P256_SHA256_FIXED_SIGNING).unwrap();
    let ec = |crv: &str, point: &[u8]| {
        let half = (point.len() - 1) / 2;
        json!({"kty": "EC", "crv": crv, "x": B64.encode(&point[1..=half]), "y": B64.encode(&point[half + 1..])})
    };
    let set = json!({"keys": [ec("P-256", p256.public_key().as_ref()), ec("P-521", keys().ec.public_key().as_ref())]});
    let t = sign(json!({"alg": "ES512"}), &claims().to_string());
    let fixture = fixture_with(vec![Ok(set.to_string())], Vec::new());
    assert!(matches!(verdict(&fixture.auth, &t).await, Verdict::Accepted { .. }));
}

#[tokio::test]
async fn refused_tokens() {
    let mut expired = claims();
    expired["exp"] = json!(now() - 600);
    assert_invalid(&token(expired)).await;
    let mut early = claims();
    early["nbf"] = json!(now() + 600);
    assert_invalid(&token(early)).await;
    let mut other_audience = claims();
    other_audience["aud"] = json!(["admin"]);
    assert_invalid(&token(other_audience)).await;
    let mut no_audience = claims();
    no_audience.as_object_mut().unwrap().remove("aud");
    assert_invalid(&token(no_audience)).await;
    let mut no_subject = claims();
    no_subject.as_object_mut().unwrap().remove("sub");
    assert_invalid(&token(no_subject)).await;
    // The names alone pass nimbus's check; Java refuses these since #358
    let mut null_expiry = claims();
    null_expiry["exp"] = json!(null);
    assert_invalid(&token(null_expiry)).await;
    // In milliseconds, this wraps around to the year 2033
    let mut long_past = claims();
    long_past["exp"] = json!(-18_446_742_073_709_551_i64);
    assert_invalid(&token(long_past)).await;
    let mut far_off = claims();
    far_off["nbf"] = json!(i64::MAX);
    assert_invalid(&token(far_off)).await;
    let mut null_subject = claims();
    null_subject["sub"] = json!(null);
    assert_invalid(&token(null_subject)).await;
    // An ID token, or any other typed JWT
    assert_invalid(&sign(
        json!({"alg": "RS256", "kid": "k1", "typ": "id+jwt"}),
        &claims().to_string(),
    ))
    .await;
    // A member named twice
    let twice = format!(
        r#"{{"iss":"{OTHER_ISSUER}","iss":"{ISSUER}","aud":"{AUDIENCE}","sub":"x","exp":{}}}"#,
        now() + 60
    );
    assert_invalid(&sign(json!({"alg": "RS256", "kid": "k1"}), &twice)).await;
    // A JWT never has an unencoded payload (RFC 7797 section 7)
    assert_invalid(&sign(
        json!({"alg": "RS256", "kid": "k1", "b64": false}),
        &claims().to_string(),
    ))
    .await;
    // Tampered
    let good = token(claims());
    let (rest, _) = good.rsplit_once('.').unwrap();
    let mut other = claims();
    other["sub"] = json!("admin");
    let forged = token(other);
    let (_, forged_sig) = forged.rsplit_once('.').unwrap();
    assert_invalid(&format!("{rest}.{forged_sig}")).await;
    // Critical parameters nobody here understands
    assert_invalid(&sign(
        json!({"alg": "RS256", "kid": "k1", "crit": ["exp"], "exp": 1}),
        &claims().to_string(),
    ))
    .await;
    assert_invalid("not.a.token").await;
}

#[tokio::test]
async fn an_unlisted_issuer_or_hmac_token_is_refused_without_fetching_keys() {
    let f = fixture();
    let mut other = claims();
    other["iss"] = json!(OTHER_ISSUER);
    assert!(matches!(
        verdict(&f.auth, &token(other)).await,
        Verdict::Unauthorized(CHALLENGE_INVALID_TOKEN)
    ));
    let hmac = format!(
        "{}.{}.{}",
        B64.encode(r#"{"alg":"HS256"}"#),
        B64.encode(claims().to_string()),
        B64.encode("sig")
    );
    assert!(matches!(
        verdict(&f.auth, &hmac).await,
        Verdict::Unauthorized(CHALLENGE_INVALID_TOKEN)
    ));
    assert_eq!(f.fetches.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_missing_non_bearer_or_repeated_authorization_is_challenged() {
    let f = fixture();
    assert!(matches!(f.auth.check(&[]).await, Verdict::Unauthorized(CHALLENGE)));
    assert!(matches!(
        f.auth.check(&["Basic YTpi"]).await,
        Verdict::Unauthorized(CHALLENGE)
    ));
    let t = format!("Bearer {}", token(claims()));
    assert!(matches!(
        f.auth.check(&[&t, &t]).await,
        Verdict::Unauthorized(CHALLENGE)
    ));
    let lower = format!("bearer   {}  ", token(claims()));
    assert!(matches!(f.auth.check(&[&lower]).await, Verdict::Accepted { .. }));
}

#[tokio::test]
async fn keys_that_cannot_be_had_are_503() {
    let f = fixture_with(vec![Err("connect timed out".to_owned())], Vec::new());
    assert!(matches!(verdict(&f.auth, &token(claims())).await, Verdict::Unavailable));
    assert_eq!(f.fetches.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_unknown_key_id_fetches_again_within_the_rate_limit_then_is_401() {
    // The keys hold k0; tokens name k1
    let f = fixture_with(vec![Ok(jwks("k0"))], Vec::new());
    for _ in 0..3 {
        assert!(matches!(
            verdict(&f.auth, &token(claims())).await,
            Verdict::Unauthorized(CHALLENGE_INVALID_TOKEN)
        ));
    }
    // One load, one fetch again for the unknown id, then the window is spent
    assert_eq!(f.fetches.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_rotated_key_is_found_by_fetching_again() {
    let f = fixture_with(vec![Ok(jwks("k0")), Ok(jwks("k1"))], Vec::new());
    assert!(matches!(
        verdict(&f.auth, &token(claims())).await,
        Verdict::Accepted { .. }
    ));
    assert!(matches!(
        verdict(&f.auth, &token(claims())).await,
        Verdict::Accepted { .. }
    ));
    assert_eq!(f.fetches.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn claims_are_forwarded_and_every_client_spelling_removed() {
    let f = fixture_with(
        vec![Ok(jwks("k1"))],
        vec![
            ("sub", "X-User-Id"),
            ("name", "X-User-Name"),
            ("title", "X-Title"),
            ("level", "X-Level"),
        ],
    );
    let mut c = claims();
    c["name"] = json!("Zoë 😀");
    // A control character and a number are not forwarded
    c["title"] = json!("a\r\nX-Admin: 1");
    c["level"] = json!(3);
    let Verdict::Accepted { claims, .. } = verdict(&f.auth, &token(c)).await else {
        panic!("refused");
    };
    let mut headers = Headers::new();
    headers.add("X_User_Id", "forged");
    headers.add("x-user-name", "forged");
    headers.add("x-title", "forged");
    headers.add("X-LEVEL", "forged");
    headers.add("Accept", "*/*");
    f.auth.on_upstream_request(&mut headers, Some(&claims));
    let all: Vec<(String, String)> = headers.iter().map(|(n, v)| (n.to_owned(), v.to_owned())).collect();
    assert_eq!(
        all,
        vec![
            ("Accept".to_owned(), "*/*".to_owned()),
            ("X-User-Id".to_owned(), "6f1c2d3e".to_owned()),
            ("X-User-Name".to_owned(), "Zoë 😀".to_owned()),
        ]
    );
    // A refused token forwards nothing, and the client's copies still go
    let mut headers = Headers::new();
    headers.add("X-User-Id", "forged");
    f.auth.on_upstream_request(&mut headers, None);
    assert!(headers.is_empty());
}

/// An identity provider on loopback: `/old` redirects to `/certs`, which serves the keys
async fn identity_provider(body: String) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let body = body.clone();
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                let mut head = Vec::new();
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match socket.read(&mut buffer).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buffer[..n]),
                    }
                }
                let answer = if head.starts_with(b"GET /old ") {
                    "HTTP/1.1 302 Found\r\nLocation: /certs\r\nContent-Length: 0\r\n\r\n".to_owned()
                } else if head.starts_with(b"GET /certs ") {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_owned()
                };
                let _ = socket.write_all(answer.as_bytes()).await;
            });
        }
    });
    format!("http://127.0.0.1:{port}")
}

#[tokio::test]
async fn keys_are_fetched_over_loopback_http_which_follows_no_redirect() {
    let base = identity_provider(jwks("k1")).await;
    let settings = |url: String| Settings {
        issuers: vec![(ISSUER.to_owned(), url)],
        audience: AUDIENCE.to_owned(),
        username_claim: "preferred_username".to_owned(),
        clock_skew_seconds: 60,
        jwks_cache_duration: Duration::from_secs(300),
        forward_credentials: false,
        forward_claims_as_headers: Vec::new(),
    };
    let found = JwtAuth::new(settings(format!("{base}/certs")));
    assert!(matches!(
        verdict(&found, &token(claims())).await,
        Verdict::Accepted { .. }
    ));
    // A redirect from plain http could lead off the host in cleartext
    let redirected = JwtAuth::new(settings(format!("{base}/old")));
    assert!(matches!(
        verdict(&redirected, &token(claims())).await,
        Verdict::Unavailable
    ));
    let missing = JwtAuth::new(settings(format!("{base}/nothing")));
    assert!(matches!(
        verdict(&missing, &token(claims())).await,
        Verdict::Unavailable
    ));
}
