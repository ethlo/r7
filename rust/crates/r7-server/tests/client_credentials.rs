//! ClientCredentials against a token endpoint on loopback: the cases Java's
//! `ClientCredentialsFactoryTest` (PR #269) covered, its review findings among them, and the ones
//! async Rust adds (a caller that goes away mid-exchange). No token or key is kept in the
//! repository: they are made here.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::PublicKeyComponents;
use aws_lc_rs::signature::{self, KeyPair, RsaKeyPair};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD as B64};
use r7_server::client_credentials::{ClientCredentials, Settings, Verdict};
use r7_server::jwt::KeySource;
use serde_json::json;

const ISSUER: &str = "https://auth.example.com/realms/tenant-a";
const AUDIENCE: &str = "billing";

fn key() -> &'static RsaKeyPair {
    static KEY: std::sync::OnceLock<RsaKeyPair> = std::sync::OnceLock::new();
    KEY.get_or_init(|| RsaKeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap())
}

fn jwks() -> String {
    let rsa = PublicKeyComponents::<Vec<u8>>::from(key().public_key());
    json!({"keys": [{"kty": "RSA", "kid": "k1", "use": "sig", "n": B64.encode(&rsa.n), "e": B64.encode(&rsa.e)}]})
        .to_string()
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

fn claims() -> serde_json::Value {
    json!({"iss": ISSUER, "aud": AUDIENCE, "sub": "svc-7f3a", "exp": now() + 300, "client_id": "gateway", "azp": "gateway-azp"})
}

fn token(claims: &serde_json::Value) -> String {
    let header = json!({"alg": "RS256", "kid": "k1", "typ": "JWT"});
    let input = format!("{}.{}", B64.encode(header.to_string()), B64.encode(claims.to_string()));
    let mut out = vec![0; key().public_modulus_len()];
    key()
        .sign(
            &signature::RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            input.as_bytes(),
            &mut out,
        )
        .unwrap();
    format!("{input}.{}", B64.encode(out))
}

fn token_response(claims: &serde_json::Value) -> String {
    json!({"access_token": token(claims), "token_type": "Bearer", "expires_in": 300}).to_string()
}

fn access_token(response: &str) -> String {
    serde_json::from_str::<serde_json::Value>(response).unwrap()["access_token"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
}

/// A token endpoint on loopback: every request it read, and how many.
struct Endpoint {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
    asked: Arc<AtomicUsize>,
}

fn endpoint(answer: impl Fn(&str, &mut TcpStream) + Send + Sync + 'static) -> Endpoint {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let asked = Arc::new(AtomicUsize::new(0));
    let (seen, counter, answer) = (requests.clone(), asked.clone(), Arc::new(answer));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let (seen, counter, answer) = (seen.clone(), counter.clone(), answer.clone());
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut request = String::new();
                    while !request.ends_with("\r\n\r\n") {
                        if reader.read_line(&mut request).unwrap_or(0) == 0 {
                            return;
                        }
                    }
                    let length = request
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")?
                                .trim()
                                .parse()
                                .ok()
                        })
                        .unwrap_or(0);
                    let mut body = vec![0; length];
                    if reader.read_exact(&mut body).is_err() {
                        return;
                    }
                    request.push_str(&String::from_utf8_lossy(&body));
                    counter.fetch_add(1, Ordering::SeqCst);
                    seen.lock().unwrap().push(request.clone());
                    answer(&request, &mut stream);
                }
            });
        }
    });
    Endpoint {
        url: format!("http://127.0.0.1:{port}/realms/tenant-a/protocol/openid-connect/token"),
        requests,
        asked,
    }
}

fn answering(status: &'static str, body: String) -> Endpoint {
    endpoint(move |_, stream| respond(stream, status, &body))
}

fn settings(url: &str) -> Settings {
    Settings {
        token_url: url.to_owned(),
        issuer: ISSUER.to_owned(),
        audience: AUDIENCE.to_owned(),
        scope: None,
        realm: None,
        max_concurrent_exchanges: 16,
        response_timeout: Duration::from_millis(300),
    }
}

fn keys(answer: Result<String, String>) -> Arc<KeySource> {
    Arc::new(KeySource::with_fetcher(
        Arc::new(move || {
            let answer = answer.clone();
            Box::pin(async move { answer })
        }),
        Duration::from_secs(300),
    ))
}

fn filter_with(settings: Settings) -> ClientCredentials {
    ClientCredentials::with_key_source(settings, keys(Ok(jwks())))
}

fn filter(endpoint: &Endpoint) -> ClientCredentials {
    filter_with(settings(&endpoint.url))
}

fn basic(credentials: &str) -> String {
    format!("Basic {}", STANDARD.encode(credentials))
}

async fn check(filter: &ClientCredentials, credentials: &str) -> Verdict {
    filter.check(&[&basic(credentials)]).await
}

fn accepted(verdict: Verdict) -> r7_server::client_credentials::Token {
    match verdict {
        Verdict::Accepted(token) => token,
        other => panic!("not accepted: {other:?}"),
    }
}

#[tokio::test]
async fn credentials_are_exchanged_for_a_verified_token() {
    let response = token_response(&claims());
    let issued = access_token(&response);
    let endpoint = answering("200 OK", response);
    let filter = filter_with(Settings {
        scope: Some("billing.read billing:write".to_owned()),
        ..settings(&endpoint.url)
    });
    let token = accepted(check(&filter, "gate way:s3cr&t:x").await);
    assert_eq!(&*token.value, issued);
    assert_eq!(token.issuer.as_deref(), Some(ISSUER));
    assert_eq!(token.subject, "svc-7f3a");
    assert_eq!(token.username, "gateway");
    let request = endpoint.requests.lock().unwrap()[0].clone();
    assert!(
        request.starts_with("POST /realms/tenant-a/protocol/openid-connect/token HTTP/1.1\r\n"),
        "{request}"
    );
    // RFC 6749 §2.3.1: form-urlencoded, then joined and Base64'd
    let sent = STANDARD.encode("gate+way:s3cr%26t%3Ax");
    assert!(
        request.contains(&format!("authorization: Basic {sent}\r\n")),
        "{request}"
    );
    assert!(
        request.contains("content-type: application/x-www-form-urlencoded\r\n"),
        "{request}"
    );
    assert!(
        request.ends_with("\r\n\r\ngrant_type=client_credentials&scope=billing.read+billing%3Awrite"),
        "{request}"
    );
}

#[tokio::test]
async fn a_token_is_reused_until_it_nears_its_expiry() {
    let endpoint = answering("200 OK", token_response(&claims()));
    let filter = filter(&endpoint);
    let first = accepted(check(&filter, "gateway:s3cret").await);
    let again = accepted(check(&filter, "gateway:s3cret").await);
    assert_eq!(first.value, again.value);
    assert_eq!(endpoint.asked.load(Ordering::SeqCst), 1);
    accepted(check(&filter, "other:s3cret").await);
    assert_eq!(endpoint.asked.load(Ordering::SeqCst), 2);
    assert_eq!(filter.cached_tokens(), 2);
}

#[tokio::test]
async fn a_token_about_to_expire_is_used_once_and_not_cached() {
    let mut short = claims();
    short["exp"] = json!(now() + 20);
    let endpoint = answering("200 OK", token_response(&short));
    let filter = filter(&endpoint);
    accepted(check(&filter, "gateway:s3cret").await);
    accepted(check(&filter, "gateway:s3cret").await);
    assert_eq!(endpoint.asked.load(Ordering::SeqCst), 2);
    assert_eq!(filter.cached_tokens(), 0);
}

#[tokio::test]
async fn the_username_is_client_id_then_azp_then_the_basic_id() {
    for (drop, blank, expected) in [
        (vec![], vec![], "gateway"),
        (vec!["client_id"], vec![], "gateway-azp"),
        (vec![], vec!["client_id"], "gateway-azp"),
        (vec!["client_id", "azp"], vec![], "basic-id"),
    ] {
        let mut claims = claims();
        for name in drop {
            claims.as_object_mut().unwrap().remove(name);
        }
        for name in blank {
            claims[name] = json!("  ");
        }
        let endpoint = answering("200 OK", token_response(&claims));
        let token = accepted(check(&filter(&endpoint), "basic-id:s3cret").await);
        assert_eq!(token.username, expected);
    }
}

#[tokio::test]
async fn refused_credentials_are_401_and_never_cached() {
    let endpoint = answering("401 Unauthorized", json!({"error": "invalid_client"}).to_string());
    let filter = filter(&endpoint);
    assert_eq!(check(&filter, "gateway:wrong").await, Verdict::Unauthorized);
    assert_eq!(check(&filter, "gateway:wrong").await, Verdict::Unauthorized);
    assert_eq!(endpoint.asked.load(Ordering::SeqCst), 2);
    assert_eq!(filter.cached_tokens(), 0);
    assert_eq!(filter.challenge, "Basic realm=\"Secure Area\"");
}

#[tokio::test]
async fn a_400_is_401_only_for_errors_about_the_credentials() {
    for (error, expected) in [
        ("invalid_client", Verdict::Unauthorized),
        ("unauthorized_client", Verdict::Unauthorized),
        ("invalid_grant", Verdict::Unauthorized),
        ("invalid_scope", Verdict::Unavailable),
        ("unsupported_grant_type", Verdict::Unavailable),
    ] {
        let endpoint = answering("400 Bad Request", json!({"error": error}).to_string());
        assert_eq!(check(&filter(&endpoint), "gateway:s3cret").await, expected, "{error}");
    }
    let endpoint = answering("400 Bad Request", "not json".to_owned());
    assert_eq!(check(&filter(&endpoint), "gateway:s3cret").await, Verdict::Unavailable);
}

#[tokio::test]
async fn anything_but_a_verified_bearer_token_is_503() {
    let good = claims();
    let mut other_audience = claims();
    other_audience["aud"] = json!("someone-else");
    let mut other_issuer = claims();
    other_issuer["iss"] = json!("https://auth.example.com/realms/tenant-b");
    let cases = [
        ("500 Internal Server Error", "{}".to_owned()),
        ("302 Found", "{}".to_owned()),
        ("200 OK", "not json".to_owned()),
        ("200 OK", "[]".to_owned()),
        ("200 OK", json!({"token_type": "Bearer"}).to_string()),
        (
            "200 OK",
            json!({"access_token": token(&good), "token_type": "mac"}).to_string(),
        ),
        ("200 OK", json!({"access_token": token(&good)}).to_string()),
        (
            "200 OK",
            json!({"access_token": "opaque-token", "token_type": "Bearer"}).to_string(),
        ),
        (
            "200 OK",
            json!({"access_token": format!("{}\r\nX-Evil: 1", token(&good)), "token_type": "Bearer"}).to_string(),
        ),
        ("200 OK", token_response(&other_audience)),
        ("200 OK", token_response(&other_issuer)),
    ];
    for (status, body) in cases {
        let endpoint = answering(status, body.clone());
        let filter = filter(&endpoint);
        assert_eq!(
            check(&filter, "gateway:s3cret").await,
            Verdict::Unavailable,
            "{status} {body}"
        );
        assert_eq!(filter.cached_tokens(), 0);
    }
}

#[tokio::test]
async fn keys_that_cannot_be_fetched_are_503() {
    let endpoint = answering("200 OK", token_response(&claims()));
    let filter = ClientCredentials::with_key_source(settings(&endpoint.url), keys(Err("refused".to_owned())));
    assert_eq!(check(&filter, "gateway:s3cret").await, Verdict::Unavailable);
}

#[tokio::test]
async fn an_unreachable_endpoint_is_503() {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let filter = filter_with(settings(&format!("http://127.0.0.1:{port}/token")));
    assert_eq!(check(&filter, "gateway:s3cret").await, Verdict::Unavailable);
}

/// A port no socket can have passes the URL checks and fails here, without the URL in the error.
#[tokio::test]
async fn a_token_url_that_cannot_be_connected_to_is_503() {
    let filter = filter_with(settings("http://127.0.0.1:65536/token?key=k3y"));
    assert_eq!(check(&filter, "gateway:s3cret").await, Verdict::Unavailable);
}

#[tokio::test]
async fn an_oversized_token_response_is_503() {
    let endpoint = answering("200 OK", format!("{{\"pad\":\"{}\"}}", "x".repeat(64 * 1024)));
    assert_eq!(check(&filter(&endpoint), "gateway:s3cret").await, Verdict::Unavailable);
}

/// The head arrives, the body never does: cut at connect + response timeout.
#[tokio::test]
async fn a_stalled_body_is_503_within_the_deadline() {
    let endpoint = endpoint(|_, stream| {
        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{{");
        std::thread::sleep(Duration::from_secs(30));
    });
    let started = Instant::now();
    assert_eq!(check(&filter(&endpoint), "gateway:s3cret").await, Verdict::Unavailable);
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
}

/// A 401 is answered from its status: a body that stalls, or is larger than any token response,
/// is never read.
#[tokio::test]
async fn a_401_is_401_whatever_its_body_does() {
    let stalled = endpoint(|_, stream| {
        let _ = write!(stream, "HTTP/1.1 401 Unauthorized\r\nContent-Length: 100\r\n\r\n{{");
        std::thread::sleep(Duration::from_secs(30));
    });
    let started = Instant::now();
    assert_eq!(check(&filter(&stalled), "gateway:wrong").await, Verdict::Unauthorized);
    assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
    let oversized = answering("401 Unauthorized", "x".repeat(128 * 1024));
    assert_eq!(check(&filter(&oversized), "gateway:wrong").await, Verdict::Unauthorized);
}

/// The cap holds until the token is verified, not just until the response head: with one slot
/// and a body on its way, other credentials are shed.
#[tokio::test]
async fn the_cap_covers_the_whole_exchange() {
    let body = token_response(&claims());
    let endpoint = endpoint(move |request, stream| {
        if request.contains(&format!("Basic {}", STANDARD.encode("slow:s3cret"))) {
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{{", body.len());
            let _ = stream.flush();
            std::thread::sleep(Duration::from_millis(1500));
            let _ = stream.write_all(&body.as_bytes()[1..]);
        } else {
            respond(stream, "200 OK", &body);
        }
    });
    let filter = Arc::new(ClientCredentials::with_key_source(
        Settings {
            max_concurrent_exchanges: 1,
            response_timeout: Duration::from_secs(5),
            ..settings(&endpoint.url)
        },
        keys(Ok(jwks())),
    ));
    let slow = {
        let filter = filter.clone();
        tokio::spawn(async move { check(&filter, "slow:s3cret").await })
    };
    while endpoint.asked.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let started = Instant::now();
    assert_eq!(check(&filter, "other:s3cret").await, Verdict::Unavailable);
    assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
    accepted(slow.await.unwrap());
    // The slot is free again
    accepted(check(&filter, "other:s3cret").await);
}

#[tokio::test]
async fn concurrent_requests_with_the_same_credentials_share_one_exchange() {
    let body = token_response(&claims());
    let endpoint = endpoint(move |_, stream| {
        std::thread::sleep(Duration::from_millis(300));
        respond(stream, "200 OK", &body);
    });
    let filter = Arc::new(filter(&endpoint));
    let waiting: Vec<_> = (0..20)
        .map(|_| {
            let filter = filter.clone();
            tokio::spawn(async move { check(&filter, "gateway:s3cret").await })
        })
        .collect();
    for request in waiting {
        accepted(request.await.unwrap());
    }
    assert_eq!(endpoint.asked.load(Ordering::SeqCst), 1);
}

/// The first caller's client goes away mid-exchange: the exchange carries on for the others.
#[tokio::test]
async fn a_caller_that_goes_away_does_not_cancel_the_shared_exchange() {
    let body = token_response(&claims());
    let endpoint = endpoint(move |_, stream| {
        std::thread::sleep(Duration::from_millis(300));
        respond(stream, "200 OK", &body);
    });
    let filter = Arc::new(filter(&endpoint));
    let first = {
        let filter = filter.clone();
        tokio::spawn(async move { check(&filter, "gateway:s3cret").await })
    };
    while endpoint.asked.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    first.abort();
    accepted(check(&filter, "gateway:s3cret").await);
    assert_eq!(endpoint.asked.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn no_exchange_without_one_well_formed_basic_credential() {
    let endpoint = answering("200 OK", token_response(&claims()));
    let filter = filter(&endpoint);
    let good = basic("gateway:s3cret");
    let no_colon = basic("gateway");
    let no_id = basic(":s3cret");
    let no_secret = basic("gateway:");
    for values in [
        vec![],
        vec![good.as_str(), good.as_str()],
        vec!["Bearer abc"],
        vec!["Basic"],
        vec!["Basic   "],
        vec!["Basic not*base64"],
        vec![no_colon.as_str()],
        vec![no_id.as_str()],
        vec![no_secret.as_str()],
    ] {
        assert_eq!(filter.check(&values).await, Verdict::Unauthorized, "{values:?}");
    }
    assert_eq!(endpoint.asked.load(Ordering::SeqCst), 0);
    // The scheme is case-insensitive, and surrounding space is not part of the credentials
    accepted(
        filter
            .check(&[&format!("bASIC  {}  ", STANDARD.encode("gateway:s3cret"))])
            .await,
    );
}

#[tokio::test]
async fn the_challenge_names_the_configured_realm() {
    let filter = filter_with(Settings {
        realm: Some("Legacy \"A\"".to_owned()),
        ..settings("http://127.0.0.1:9/token")
    });
    assert_eq!(filter.challenge, "Basic realm=\"Legacy \\\"A\\\"\"");
    assert!(!format!("{filter:?}").contains("s3cret"));
}

/// Through a running gateway: the upstream sees the token and never the client's secret.
#[test]
fn the_upstream_gets_the_token_in_place_of_the_credentials() {
    let response = token_response(&claims());
    let issued = access_token(&response);
    let keys = jwks();
    let idp = endpoint(move |request, stream| {
        if request.starts_with("GET /keys ") {
            respond(stream, "200 OK", &keys);
        } else {
            respond(stream, "200 OK", &response);
        }
    });
    let seen = Arc::new(Mutex::new(String::new()));
    let upstream = {
        let seen = seen.clone();
        endpoint(move |request, stream| {
            *seen.lock().unwrap() = request.to_owned();
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        })
    };
    let upstream_port = upstream
        .url
        .split(':')
        .nth(2)
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .to_owned();
    let idp_base = idp.url.split("/realms").next().unwrap().to_owned();
    let routes = format!(
        "routes:\n  - id: legacy\n    match:\n      - PathPrefix: {{prefix: /}}\n    upstream:\n      targets:\n        - url: http://127.0.0.1:{upstream_port}\n    filters:\n      - ClientCredentials:\n          token_url: '{}'\n          jwks_url: '{idp_base}/keys'\n          issuer: '{ISSUER}'\n          audience: {AUDIENCE}\n",
        idp.url
    );
    let env = |name: &str| {
        (name == "R7_FINGERPRINT_KEY").then(|| "compat-fingerprint-key-of-at-least-32-characters".to_owned())
    };
    let snapshot = r7_core::build::build_from("routes.yaml".as_ref(), &routes, &env).expect("routes.yaml");
    let server = r7_config::server::load("server.yaml".as_ref(), None, &env).expect("server.yaml");
    let runtime = r7_server::runtime::Runtime::new(&server, &snapshot, r7_server::runtime::Shared::default())
        .expect("the routes start");
    let gateway = r7_server::reload::Gateway::new(runtime);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let _ = r7_server::server::serve_gateway(listener, gateway).await;
        });
    });
    let ask = |authorization: &str| {
        let mut client = TcpStream::connect(address).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(
            client,
            "GET /a HTTP/1.1\r\nHost: api.example.com\r\nAuthorization: {authorization}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        let _ = client.read_to_string(&mut answer);
        answer
    };
    let answer = ask(&basic("gateway:s3cret"));
    assert!(answer.starts_with("HTTP/1.1 200 "));
    let request = seen.lock().unwrap().clone();
    assert!(request.contains(&format!("authorization: Bearer {issued}\r\n")));
    assert_eq!(request.to_ascii_lowercase().matches("authorization:").count(), 1);
    assert!(!request.contains(&STANDARD.encode("gateway:s3cret")));
    let refused = ask("Bearer something");
    assert!(refused.starts_with("HTTP/1.1 401 "));
    assert!(
        refused
            .to_ascii_lowercase()
            .contains("www-authenticate: basic realm=\"secure area\"")
    );
}
