//! The cases of `compat/config/gateway` that are refused while the file is read, before any
//! binding: by the YAML reader or by interpolation. The rest of the corpus needs the models.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use r7_config::ConfigError;
use r7_config::source::{Source, interpolate_document};
use r7_config::yaml::parse;
use serde_json::Value;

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

/// The stderr lines the Java loader prints for the case, as far as reading goes.
fn read(case: &str) -> Vec<String> {
    let text = std::fs::read_to_string(root().join("gateway/cases").join(case).join("routes.yaml")).unwrap();
    let file = Path::new("<case>/routes.yaml");
    let env = environment();
    let mut document = match parse(&text) {
        Ok(document) => document,
        Err(problem) => return ConfigError::new(vec![problem]).in_file(file, |_| None).lines(),
    };
    match interpolate_document(&mut document, |name| env.get(name).cloned()) {
        Ok(()) => Vec::new(),
        Err(error) => {
            let source = Source::new(&document);
            error.in_file(file, |path| source.position(path)).lines()
        }
    }
}

fn expected(case: &str) -> Vec<String> {
    let text = std::fs::read_to_string(root().join("gateway/cases").join(case).join("expected.json")).unwrap();
    let json: Value = serde_json::from_str(&text).unwrap();
    json["stderr"].as_str().unwrap().lines().map(str::to_owned).collect()
}

#[test]
fn refusals_while_reading_match_java() {
    for case in ["yaml-alias", "yaml-two-documents", "yaml-tag", "env-variable-missing"] {
        assert_eq!(read(case), expected(case), "{case}");
    }
}

#[test]
fn a_syntax_error_is_refused_with_its_own_explanation() {
    let lines = read("yaml-syntax-error");
    assert!(
        lines[0].starts_with("<case>/routes.yaml:") && lines[0].contains(": invalid YAML: "),
        "{lines:?}"
    );
    assert_eq!(lines[1], "<case>/routes.yaml: 1 error");
}

#[test]
fn every_routes_file_of_the_corpus_reads() {
    let mut refused = Vec::new();
    for dir in ["gateway/cases", "gateway/docs"] {
        for entry in std::fs::read_dir(root().join(dir)).unwrap() {
            let case = entry.unwrap().path();
            let Ok(text) = std::fs::read_to_string(case.join("routes.yaml")) else {
                continue;
            };
            let java_refused_reading = std::fs::read_to_string(case.join("expected.json")).is_ok_and(|e| {
                e.contains("invalid YAML")
                    || e.contains("is an alias")
                    || e.contains("is a YAML tag")
                    || e.contains("second YAML document")
            });
            if parse(&text).is_err() != java_refused_reading {
                refused.push(case.display().to_string());
            }
        }
    }
    assert!(refused.is_empty(), "read differently from Java: {refused:?}");
}
