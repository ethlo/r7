//! `compat/vectors/regexes.json`: what `java.util.regex` means by the syntax this engine reads
//! differently, unless it is translated.

use std::path::PathBuf;

use r7_core::regex::{compile, whole_input};
use serde_json::Value;

fn vectors() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../compat/vectors/regexes.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn code(hex: &str) -> u32 {
    u32::from_str_radix(hex, 16).unwrap()
}

#[test]
fn classes_match_what_java_matches() {
    let vectors = vectors();
    let beyond = vectors["beyond_ff"].as_array().unwrap();
    let characters: Vec<u32> = (0..=0xFF)
        .chain(beyond.iter().map(|c| code(c.as_str().unwrap())))
        .collect();
    let mut wrong = Vec::new();
    for case in vectors["classes"].as_array().unwrap() {
        let pattern = case["pattern"].as_str().unwrap();
        let java: Vec<(u32, u32)> = case["matches"]
            .as_str()
            .unwrap()
            .split_whitespace()
            .map(|range| range.split_once('-').unwrap_or((range, range)))
            .map(|(from, to)| (code(from), code(to)))
            .collect();
        let regex = whole_input(pattern).unwrap_or_else(|e| panic!("{pattern}: {e}"));
        for &c in &characters {
            let expected = java.iter().any(|(from, to)| (*from..=*to).contains(&c));
            let text = char::from_u32(c).unwrap().to_string();
            if regex.is_match(&text).unwrap() != expected {
                wrong.push(format!("{pattern}: U+{c:04X}, Java {expected}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn patterns_are_found_where_java_finds_them() {
    for case in vectors()["finds"].as_array().unwrap() {
        let regex = compile(case["pattern"].as_str().unwrap()).unwrap();
        let found = regex.is_match(case["text"].as_str().unwrap()).unwrap();
        assert_eq!(found, case["found"].as_bool().unwrap(), "{case}");
    }
}

/// Java takes the first two: what an `&&` with nothing after it matches there depends on how what
/// is before it is written.
#[test]
fn what_is_not_supported_is_refused() {
    for pattern in ["[a&&]", "[a&&&b]", "\\N{DIGIT ONE}", "[\\N{DIGIT ONE}]"] {
        assert!(compile(pattern).is_err(), "{pattern}");
    }
}

#[test]
fn malformed_classes_are_refused_as_java_refuses_them() {
    for pattern in [
        "[]",
        "[^]",
        "[a",
        "[a[b]",
        "[b-a]",
        "[a-\\d]",
        "[&&a",
        "[\\p{Alpha]",
        "\\p{Alpha",
        "\\P{Digit",
        "\\p{^L}",
        "[\\",
        "\\x{110000}",
        "[\\x4]",
        "\\08",
    ] {
        assert!(compile(pattern).is_err(), "{pattern}");
    }
}
