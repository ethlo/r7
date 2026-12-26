//! `compat/vectors/cidr-ranges.json`: address ranges parsed, refused and matched as Java does.

use std::path::PathBuf;

use r7_config::cidr::{CidrRange, parse_literal};
use serde_json::Value;

fn vectors() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../compat/vectors/cidr-ranges.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn parse() {
    for case in vectors()["parse"].as_array().unwrap() {
        let cidr = case["cidr"].as_str().unwrap();
        match (CidrRange::parse(cidr), case.get("range"), case.get("error")) {
            (Ok(range), Some(expected), _) => assert_eq!(range.to_string(), expected.as_str().unwrap(), "{cidr}"),
            (Err(message), _, Some(expected)) => assert_eq!(message, expected.as_str().unwrap(), "{cidr}"),
            (got, _, _) => panic!("{cidr}: got {got:?}, expected {case}"),
        }
    }
}

#[test]
fn contains() {
    for case in vectors()["contains"].as_array().unwrap() {
        let range = CidrRange::parse(case["cidr"].as_str().unwrap()).unwrap();
        let address = parse_literal(case["address"].as_str().unwrap()).unwrap();
        assert_eq!(range.contains(address), case["contains"].as_bool().unwrap(), "{case}");
    }
}

#[test]
fn blank_is_java_blank() {
    let blank = "CIDR must not be null or blank";
    assert_eq!(CidrRange::parse("\u{1C}").unwrap_err(), blank);
    assert_eq!(CidrRange::parse("\u{2003}").unwrap_err(), blank);
    assert!(
        CidrRange::parse("\u{A0}")
            .unwrap_err()
            .starts_with("Invalid IP or CIDR notation: ")
    );
}
