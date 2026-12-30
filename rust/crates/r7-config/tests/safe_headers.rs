//! `compat/vectors/safe-headers.json`: the headers whose values the journal keeps as they are.

use std::path::PathBuf;

use r7_config::safe_headers::{HeaderNameSet, SAFE_REQUEST_HEADERS, SAFE_RESPONSE_HEADERS};
use serde_json::Value;

#[test]
fn the_lists_are_the_expected_ones() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../compat/vectors/safe-headers.json");
    let vectors: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    for (key, ours) in [("request", SAFE_REQUEST_HEADERS), ("response", SAFE_RESPONSE_HEADERS)] {
        let expected: Vec<&str> = vectors[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let mut ours = ours.to_vec();
        ours.sort_unstable();
        assert_eq!(ours, expected, "{key}");
    }
}

#[test]
fn every_name_is_compared_without_case() {
    let set = HeaderNameSet::resolve(&["Content-Type"], ["X-Extra"], []);
    assert!(set.contains("content-type") && set.contains("CONTENT-TYPE"));
    assert!(set.contains("x-extra"));
    let replaced = HeaderNameSet::resolve(&["accept"], [], ["X-Only"]);
    assert!(replaced.contains("x-only") && !replaced.contains("accept"));
}
