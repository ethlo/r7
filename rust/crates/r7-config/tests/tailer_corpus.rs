//! `compat/config/tailer`: every case's tailer.yaml (or the defaults where it has none) refused with
//! Java's message, or read to the settings Java shows.

use std::path::{Path, PathBuf};

use r7_config::{tailer, yaml};
use serde_json::{Value, json};

#[test]
fn tailer_yaml_as_java_reads_it() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../compat/config/tailer");
    let mut failures = Vec::new();
    let mut checked = 0;
    for dir in ["cases", "docs"].map(|kind| std::fs::read_dir(root.join(kind)).unwrap()) {
        for case in dir {
            let case = case.unwrap().path();
            let expected: Value = serde_json::from_slice(&std::fs::read(case.join("expected.json")).unwrap()).unwrap();
            let file = Path::new("<case>/tailer.yaml");
            let text = match std::fs::read(case.join("tailer.yaml")) {
                Ok(bytes) => yaml::decode(file, bytes).map(Some),
                Err(_) => Ok(None),
            };
            let got = match text.and_then(|text| tailer::load(file, text.as_deref(), &|_| None)) {
                Ok(config) => json!({"valid": true, "effective": config.effective()}),
                Err(error) => json!({"valid": false, "error": error.lines().join("\n")}),
            };
            checked += 1;
            if got != expected {
                failures.push(format!("{}: {got}\n  expected {expected}", case.display()));
            }
        }
    }
    assert!(checked >= 26, "only {checked} cases");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
