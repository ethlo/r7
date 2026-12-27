//! `compat/config/tailer` and `compat/config/reaper`: every case's file (or the defaults where it has
//! none) refused with Java's message, or read to the settings Java shows.

use std::path::{Path, PathBuf};

use r7_config::{ConfigError, reaper, tailer, yaml};
use serde_json::{Value, json};

#[test]
fn tailer_yaml_as_java_reads_it() {
    let effective = |file: &Path, text: Option<&str>| Ok(tailer::load(file, text, &|_| None)?.effective());
    assert!(checked("tailer", effective) >= 26);
}

#[test]
fn reaper_yaml_as_java_reads_it() {
    let effective = |file: &Path, text: Option<&str>| Ok(reaper::load(file, text, &|_| None)?.effective());
    assert!(checked("reaper", effective) >= 11);
}

/// How many cases there are, all as expected.
fn checked(process: &str, effective: impl Fn(&Path, Option<&str>) -> Result<Value, ConfigError>) -> usize {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../compat/config");
    let mut failures = Vec::new();
    let mut checked = 0;
    for dir in ["cases", "docs"].map(|kind| std::fs::read_dir(root.join(process).join(kind)).unwrap()) {
        for case in dir {
            let case = case.unwrap().path();
            let expected: Value = serde_json::from_slice(&std::fs::read(case.join("expected.json")).unwrap()).unwrap();
            let name = format!("{process}.yaml");
            let file = Path::new("<case>").join(&name);
            let text = match std::fs::read(case.join(&name)) {
                Ok(bytes) => yaml::decode(&file, bytes).map(Some),
                Err(_) => Ok(None),
            };
            let got = match text.and_then(|text| effective(&file, text.as_deref())) {
                Ok(effective) => json!({"valid": true, "effective": effective}),
                Err(error) => json!({"valid": false, "error": error.lines().join("\n")}),
            };
            checked += 1;
            if got != expected {
                failures.push(format!("{}: {got}\n  expected {expected}", case.display()));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    checked
}
