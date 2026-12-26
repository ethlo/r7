//! `compat/vectors/target-urls.json`: each target URL refused with Java's messages, or sent to
//! the host, port and base path Java's upstream client uses.

use std::path::PathBuf;

use r7_config::validation::Validation;
use r7_core::routes::{TargetAddress, TargetConfig};
use serde_json::{Value, json};

#[test]
fn target_urls() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../compat/vectors/target-urls.json");
    let vectors: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let mut checked = 0;
    for case in vectors["targets"].as_array().unwrap() {
        let url = case["url"].as_str().unwrap();
        let mut problems = Vec::new();
        TargetConfig {
            url: Some(url.to_owned()),
        }
        .validate(&mut Validation::new(&mut problems));
        let errors: Vec<&str> = problems.iter().map(|p| p.message.as_str()).collect();
        let expected: Vec<&str> = case["errors"]
            .as_array()
            .map(|e| e.iter().map(|m| m.as_str().unwrap()).collect())
            .unwrap_or_default();
        assert_eq!(errors, expected, "{url}");
        if !expected.is_empty() {
            assert_eq!(TargetAddress::of(url), None, "{url}");
        } else {
            let address = TargetAddress::of(url).unwrap_or_else(|| panic!("{url}"));
            let actual = json!({
                "url": url,
                "host": address.host,
                "port": address.port,
                "secure": address.secure,
                "base_path": address.base_path,
                "host_header": address.host_header,
            });
            assert_eq!(&actual, case, "{url}");
        }
        checked += 1;
    }
    assert!(checked > 40, "{checked}");
}
