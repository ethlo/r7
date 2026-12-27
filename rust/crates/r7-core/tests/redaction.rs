//! `compat/vectors/fingerprints.json` and `redacted-queries.json`: values fingerprinted and
//! queries redacted as the Java journal writes them.

use std::path::PathBuf;

use r7_core::redaction::{self, Fingerprint, QueryNames};
use serde_json::Value;

fn vectors(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../compat/vectors")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(&path).expect("vectors")).expect("JSON")
}

#[test]
fn values_fingerprint_as_in_java() {
    let v = vectors("fingerprints.json");
    let fingerprint = Fingerprint::new(v["key"].as_str().unwrap());
    let cases = v["cases"].as_array().unwrap();
    assert!(cases.len() >= 10);
    for case in cases {
        let value = case["value"].as_str().unwrap();
        assert_eq!(
            fingerprint.of_text(value),
            case["fingerprint"].as_str().unwrap(),
            "{value:?}"
        );
        // A header value carries the same characters as ISO-8859-1 bytes, where it can
        if value.chars().all(|c| (c as u32) < 256) {
            let bytes: Vec<u8> = value.chars().map(|c| c as u8).collect();
            assert_eq!(
                fingerprint.of_latin1(&bytes),
                case["fingerprint"].as_str().unwrap(),
                "{value:?}"
            );
        }
    }
}

#[test]
fn queries_redact_as_in_java() {
    let v = vectors("redacted-queries.json");
    let fingerprint = Fingerprint::new(v["key"].as_str().unwrap());
    let cases = v["cases"].as_array().unwrap();
    assert!(cases.len() >= 60);
    for case in cases {
        let safe = QueryNames::new(
            case["safe"]
                .as_array()
                .unwrap()
                .iter()
                .map(|n| n.as_str().unwrap().to_owned()),
            !case["case_sensitive"].as_bool().unwrap(),
        );
        let query = case["query"].as_str().unwrap();
        // The query as the request line carries it: one byte per character
        let bytes: Vec<u8> = query.chars().map(|c| c as u8).collect();
        let redacted = redaction::latin1(&redaction::redact_query(&bytes, &safe, &fingerprint));
        assert_eq!(
            redacted,
            case["redacted"].as_str().unwrap(),
            "{query:?} case_sensitive {}",
            case["case_sensitive"]
        );

        let line = [b"GET /p?".as_slice(), &bytes, b" HTTP/1.1"].concat();
        let expected = format!("GET /p?{} HTTP/1.1", case["redacted"].as_str().unwrap());
        assert_eq!(
            redaction::latin1(&redaction::redact_request_line(&line, &safe, &fingerprint)),
            expected
        );
    }
}

#[test]
fn a_line_with_no_query_before_its_last_space_is_left_alone() {
    let fingerprint = Fingerprint::new("compat-fingerprint-key-of-at-least-32-characters");
    let safe = QueryNames::default();
    for line in [
        &b"GET /p HTTP/1.1"[..],
        b"GET /p HTTP/1.1?x=1",
        b"GET /p?x=1",
        b"HTTP/1.1 200 OK",
    ] {
        assert!(matches!(
            redaction::redact_request_line(line, &safe, &fingerprint),
            std::borrow::Cow::Borrowed(_)
        ));
    }
}
