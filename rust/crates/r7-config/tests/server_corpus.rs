//! `compat/config/gateway`: every case's server.yaml (or the built-in defaults where it has
//! none) refused with Java's lines, or read to the effective configuration Java shows.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use r7_config::{server, yaml};
use serde_json::Value;

const CPU_DEFAULT: &str = "<default for the CPU count>";

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../compat/config")
}

fn environment() -> HashMap<String, String> {
    let text = std::fs::read_to_string(root().join("environment.json")).unwrap();
    let json: Value = serde_json::from_str(&text).unwrap();
    json.as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
        .collect()
}

fn cases() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for kind in ["cases", "docs", "schema"] {
        for entry in std::fs::read_dir(root().join("gateway").join(kind)).unwrap() {
            let dir = entry.unwrap().path();
            if dir.join("expected.json").exists() {
                dirs.push(dir);
            }
        }
    }
    dirs.sort();
    dirs
}

#[test]
fn server_yaml_as_java_reads_it() {
    let base = environment();
    let mut failures = Vec::new();
    let mut checked = 0;
    for dir in cases() {
        checked += 1;
        let expected: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("expected.json")).unwrap()).unwrap();
        let case_dir = dir.canonicalize().unwrap().display().to_string();
        let mut env = base.clone();
        env.insert("COMPAT_CASE_DIR".to_owned(), case_dir.clone());
        let lookup = |name: &str| env.get(name).cloned();
        let file = Path::new("<case>/server.yaml");
        let stderr = expected["stderr"].as_str().unwrap();
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        let text = match std::fs::read(dir.join("server.yaml"))
            .ok()
            .map(|b| yaml::decode(file, b))
        {
            None => None,
            Some(Ok(text)) => Some(text),
            Some(Err(error)) => {
                let got = error.lines().join("\n");
                if got != stderr.trim_end() {
                    failures.push(format!("{name}: refused with {got:?}, expected {stderr:?}"));
                }
                continue;
            }
        };
        match server::load(file, text.as_deref(), &lookup) {
            Err(error) => {
                let got = error.lines().join("\n").replace(&case_dir, "<case>");
                if got != stderr.trim_end() {
                    failures.push(format!("{name}: refused with {got:?}, expected {stderr:?}"));
                }
            }
            Ok(_) if stderr.contains("server.yaml") => {
                failures.push(format!("{name}: read, expected {stderr:?}"));
            }
            Ok(config) => {
                if expected["exit"] != 0 {
                    continue;
                }
                let mut got = config.effective(&lookup, 4);
                // Only the Rust gateway deletes segments: beside Java's the reaper does
                let storage = got["storage"].as_object_mut().unwrap();
                assert!(storage.remove("retention").is_some());
                let in_file = text.as_deref().is_some_and(|t| t.contains("shard_count"));
                if !in_file {
                    got["storage"]["shard_count"] = Value::from(CPU_DEFAULT);
                }
                let got: Value = serde_json::from_str(&got.to_string().replace(&case_dir, "<case>")).unwrap();
                let want = &expected["effective"]["configuration"];
                if &got != want {
                    failures.push(format!("{name}: effective {got}\n  expected {want}"));
                }
            }
        }
    }
    assert!(checked > 100, "only {checked} cases");
    assert!(
        failures.is_empty(),
        "{} of {checked} differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
