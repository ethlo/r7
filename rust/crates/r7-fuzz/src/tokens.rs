//! JwtAuth's input: JWKS documents and bearer tokens.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{self, EcdsaKeyPair, KeyPair};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use r7_server::jwt::{JwtAuth, KeySet, KeySource, Settings};

const ISSUER: &str = "https://auth.example.com/realms/tenant-a";

struct Fixture {
    key: EcdsaKeyPair,
    auth: JwtAuth,
    runtime: tokio::runtime::Runtime,
}

fn fixture() -> &'static Fixture {
    static FIXTURE: OnceLock<Fixture> = OnceLock::new();
    FIXTURE.get_or_init(|| {
        // Generated per run: no key or token is kept in the repository
        let key = EcdsaKeyPair::generate(&signature::ECDSA_P256_SHA256_FIXED_SIGNING).expect("key");
        let point = key.public_key().as_ref();
        let jwks = serde_json::json!({"keys": [{
            "kty": "EC", "kid": "k1", "use": "sig", "crv": "P-256",
            "x": B64.encode(&point[1..33]), "y": B64.encode(&point[33..65]),
        }]})
        .to_string();
        let source = KeySource::with_fetcher(
            Arc::new(move || {
                let jwks = jwks.clone();
                Box::pin(async move { Ok(jwks) })
            }),
            Duration::from_secs(3600),
        );
        let settings = Settings {
            issuers: vec![(ISSUER.to_owned(), "https://auth.example.com/keys".to_owned())],
            audience: "billing".to_owned(),
            username_claim: "preferred_username".to_owned(),
            clock_skew_seconds: 60,
            jwks_cache_duration: Duration::from_secs(3600),
            forward_credentials: false,
            forward_claims_as_headers: vec![("email".to_owned(), "X-User-Email".to_owned())],
        };
        Fixture {
            key,
            auth: JwtAuth::with_sources(settings, HashMap::from([(ISSUER.to_owned(), Arc::new(source))])),
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime"),
        }
    })
}

/// The first byte picks: a JWKS document; a token whose header and payload (split at the first
/// 0xFF byte) are signed with the trusted key; or an Authorization value as sent.
pub fn jwt(data: &[u8]) {
    let Some((&which, rest)) = data.split_first() else {
        return;
    };
    match which % 3 {
        0 => {
            if let Ok(text) = std::str::from_utf8(rest) {
                let _ = KeySet::parse(text);
            }
        }
        1 => {
            let (header, payload) = match rest.iter().position(|&b| b == 0xFF) {
                Some(at) => (&rest[..at], &rest[at + 1..]),
                None => (rest, &[][..]),
            };
            let input = format!("{}.{}", B64.encode(header), B64.encode(payload));
            let fixture = fixture();
            let signature = fixture.key.sign(&SystemRandom::new(), input.as_bytes()).expect("sign");
            let token = format!("Bearer {input}.{}", B64.encode(signature.as_ref()));
            check(&token);
        }
        _ => {
            if let Ok(text) = std::str::from_utf8(rest) {
                check(text);
            }
        }
    }
}

fn check(authorization: &str) {
    let fixture = fixture();
    let verdict = fixture.runtime.block_on(fixture.auth.check(&[authorization]));
    if let r7_server::jwt::Verdict::Accepted { claims, .. } = verdict {
        let mut headers = r7_server::headers::Headers::default();
        fixture.auth.on_upstream_request(&mut headers, Some(&claims));
    }
}
