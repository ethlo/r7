//! `compat/config/gateway`: every case's routes.yaml refused with Java's lines, or built.
//! A case naming a filter not yet ported is skipped once its file has been read.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use r7_config::ConfigError;
use r7_core::build;
use r7_core::filters;
use r7_core::routes::{RouteEntry, RoutesDefinition};
use serde_json::Value;

/// Where a regular expression's refusal stops being the same: the rest is the engine's own
/// description of what is wrong.
const INVALID_REGEX: &str = "is not a valid regular expression: ";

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
            if dir.join("expected.json").exists() && dir.join("routes.yaml").exists() {
                dirs.push(dir);
            }
        }
    }
    dirs.sort();
    dirs
}

fn filter_names(definition: &RoutesDefinition) -> Vec<&str> {
    let mut names: Vec<&str> = definition.filters().iter().map(|f| f.name.as_str()).collect();
    for entry in definition.routes() {
        match entry {
            RouteEntry::Route(route) => names.extend(route.filters().iter().map(|f| f.name.as_str())),
            RouteEntry::Group(group) => {
                names.extend(group.filters().iter().map(|f| f.name.as_str()));
                for route in group.routes() {
                    names.extend(route.filters().iter().map(|f| f.name.as_str()));
                }
            }
        }
    }
    names
}

/// Where a YAML syntax error stops being the same: the rest is the parser's own wording.
const INVALID_YAML: &str = "invalid YAML: ";

/// The refusals of invalid YAML that r7 words itself, rather than the parser.
const R7_WORDED: [&str; 3] = ["levels deep", "a number longer than", "is a version r7 does not read"];

/// A line as compared: a regular expression's refusal, or a YAML syntax error, up to where the
/// engines differ.
fn comparable(line: &str) -> String {
    if let Some(at) = line.find(INVALID_REGEX) {
        return line[..at + INVALID_REGEX.len()].to_owned();
    }
    match line.find(INVALID_YAML) {
        Some(at) if !R7_WORDED.iter().any(|w| line.contains(w)) => line[..at + INVALID_YAML.len()].to_owned(),
        _ => line.to_owned(),
    }
}

fn lines(error: &ConfigError, case_dir: &str) -> Vec<String> {
    error
        .lines()
        .iter()
        .map(|l| comparable(&l.replace(case_dir, "<case>")))
        .collect()
}

#[test]
fn routes_yaml_as_java_builds_it() {
    let base = environment();
    let mut failures = Vec::new();
    let mut checked = 0;
    let mut skipped = 0;
    for dir in cases() {
        let expected: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("expected.json")).unwrap()).unwrap();
        let stderr = expected["stderr"].as_str().unwrap();
        // The gateway reads server.yaml first: a case it refuses never reaches routes.yaml
        if stderr.contains("server.yaml") {
            continue;
        }
        let case_dir = dir.canonicalize().unwrap().display().to_string();
        let mut env = base.clone();
        env.insert("COMPAT_CASE_DIR".to_owned(), case_dir.clone());
        let lookup = |name: &str| env.get(name).cloned();
        let text = std::fs::read_to_string(dir.join("routes.yaml")).unwrap();
        let file = Path::new(&case_dir).join("routes.yaml");
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        let want: Vec<String> = stderr
            .lines()
            .filter(|l| l.contains("routes.yaml"))
            .map(comparable)
            .collect();
        let got = match build::load(&file, &text, &lookup) {
            Err(error) => Some(lines(&error, &case_dir)),
            Ok((definition, _)) => {
                if filter_names(&definition).iter().any(|n| !filters::ported(n)) {
                    skipped += 1;
                    continue;
                }
                build::build_from(&file, &text, &lookup)
                    .err()
                    .map(|e| lines(&e, &case_dir))
            }
        };
        checked += 1;
        match got {
            Some(got) if got != want => failures.push(format!("{name}: refused with {got:#?}\n  expected {want:#?}")),
            None if !want.is_empty() => failures.push(format!("{name}: built, expected {want:#?}")),
            _ => {}
        }
    }
    println!("{checked} cases checked, {skipped} skipped for filters not yet ported");
    assert!(checked > 50, "only {checked} cases");
    assert!(
        failures.is_empty(),
        "{} of {checked} differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
