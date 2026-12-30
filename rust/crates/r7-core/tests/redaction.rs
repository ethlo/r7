//! `compat/vectors/fingerprints.json` and `redacted-queries.json`: values fingerprinted and
//! queries redacted as the journal writes them.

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
fn values_fingerprint_as_expected() {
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
    }
}

/// An upstream that splits on `;` reads a second parameter there.
#[test]
fn a_safe_value_with_a_semicolon_is_not_kept() {
    let (safe, fingerprint) = (QueryNames::new(["page".to_owned()], true), Fingerprint::new("k"));
    let redacted = redaction::redact_query(b"page=1;t=secret&page=2", &safe, &fingerprint);
    let expected = format!("page={}&page=2", fingerprint.of_text("1;t=secret"));
    assert_eq!(text(&redacted), expected);
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).expect("UTF-8")
}

#[test]
fn queries_redact_as_expected() {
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
        let redacted = redaction::redact_query(query.as_bytes(), &safe, &fingerprint);
        assert_eq!(
            text(&redacted),
            case["redacted"].as_str().unwrap(),
            "{query:?} case_sensitive {}",
            case["case_sensitive"]
        );

        let line = [b"GET /p?".as_slice(), query.as_bytes(), b" HTTP/1.1"].concat();
        let expected = format!("GET /p?{} HTTP/1.1", case["redacted"].as_str().unwrap());
        assert_eq!(
            text(&redaction::redact_request_line(&line, &safe, &fingerprint)),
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
