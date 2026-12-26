//! The vectors in `compat/vectors/`, which the Java implementation wrote, read back here.

use std::path::PathBuf;

use r7_config::human_units::{parse_duration, parse_size};
use serde_json::Value;

fn vectors(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../compat/vectors")
        .join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap()
}

fn expected(case: &Value) -> Result<u64, String> {
    match case.get("error") {
        Some(error) => Err(error.as_str().unwrap().to_owned()),
        None => Ok(case["value"].as_u64().unwrap()),
    }
}

#[test]
fn human_units() {
    let vectors = vectors("human-units.json");
    let mut failures = Vec::new();
    for case in vectors["durations"].as_array().unwrap() {
        let text = case["text"].as_str().unwrap();
        let got = parse_duration(text)
            .map(|d| d.as_millis() as u64)
            .map_err(|e| e.to_string());
        if got != expected(case) {
            failures.push(format!("duration {text:?}: expected {:?}, got {got:?}", expected(case)));
        }
    }
    for case in vectors["data_sizes"].as_array().unwrap() {
        let text = case["text"].as_str().unwrap();
        let got = parse_size(text).map_err(|e| e.to_string());
        if got != expected(case) {
            failures.push(format!("size {text:?}: expected {:?}, got {got:?}", expected(case)));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
