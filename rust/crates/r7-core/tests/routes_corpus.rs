//! `compat/config/gateway`: every case's routes.yaml refused with Java's lines, or built.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use r7_config::ConfigError;
use r7_config::server;
use r7_core::{build, check, view};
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
    let mut views = 0;
    for dir in cases() {
        let expected: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("expected.json")).unwrap()).unwrap();
        let stderr = expected["stderr"].as_str().unwrap();
        // The gateway reads server.yaml first: a case it refuses never reaches routes.yaml
        if stderr.lines().any(|l| l.starts_with("<case>/server.yaml")) {
            continue;
        }
        let case_dir = dir.canonicalize().unwrap().display().to_string();
        let mut env = base.clone();
        env.insert("COMPAT_CASE_DIR".to_owned(), case_dir.clone());
        let lookup = |name: &str| env.get(name).cloned();
        let file = Path::new(&case_dir).join("routes.yaml");
        let text = check::decode(&file, std::fs::read(&file).unwrap());
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        let want: Vec<String> = stderr
            .lines()
            .filter(|l| l.starts_with("<case>/routes.yaml"))
            .map(comparable)
            .collect();
        let built = text
            .and_then(|text| build::load(&file, &text, &lookup).and_then(|_| build::build_from(&file, &text, &lookup)))
            .map_err(|e| lines(&e, &case_dir));
        checked += 1;
        if let (Ok(snapshot), Some(want)) = (&built, expected["effective"].as_object()) {
            let server_text = std::fs::read_to_string(dir.join("server.yaml")).ok();
            let config = server::load(Path::new("server.yaml"), server_text.as_deref(), &lookup).unwrap();
            let security = config.storage().journal_security();
            let (request, response) = (security.safe_request_headers(), security.safe_response_headers());
            let safe = view::SafeHeaders {
                request: &request,
                response: &response,
            };
            let got = serde_json::to_value(view::Routes::of(snapshot, &safe)).expect("JSON");
            let got: Value = serde_json::from_str(&got.to_string().replace(&case_dir, "<case>")).unwrap();
            let mut want = want.clone();
            want.remove("configuration");
            let want = Value::Object(want);
            if got != want {
                failures.push(format!("{name}: view differs:\n{}", first_difference(&got, &want, "")));
            }
            views += 1;
        }
        let got = built.err();
        match got {
            Some(got) if got != want => failures.push(format!("{name}: refused with {got:#?}\n  expected {want:#?}")),
            None if !want.is_empty() => failures.push(format!("{name}: built, expected {want:#?}")),
            _ => {}
        }
    }
    println!("{checked} cases checked, {views} views compared");
    assert!(checked > 50, "only {checked} cases");
    assert!(
        failures.is_empty(),
        "{} of {checked} differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// Where two JSON values first differ, as a path and both values.
fn first_difference(got: &Value, want: &Value, path: &str) -> String {
    match (got, want) {
        (Value::Object(g), Value::Object(w)) => {
            for (k, wv) in w {
                match g.get(k) {
                    Some(gv) if gv != wv => return first_difference(gv, wv, &format!("{path}.{k}")),
                    None => return format!("{path}.{k}: missing, expected {wv}"),
                    _ => {}
                }
            }
            match g.keys().find(|k| !w.contains_key(*k)) {
                Some(k) => format!("{path}.{k}: not expected"),
                None => format!("{path}: key order or equal"),
            }
        }
        (Value::Array(g), Value::Array(w)) if g.len() == w.len() => {
            let i = (0..g.len()).find(|&i| g[i] != w[i]).unwrap_or(0);
            first_difference(&g[i], &w[i], &format!("{path}[{i}]"))
        }
        _ => format!("{path}: got {got}, expected {want}"),
    }
}
