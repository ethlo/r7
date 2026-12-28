//! `compat/config/gateway`: `r7 --validate-only` on every case, its exit status and output as
//! Java's `ConfigCheck` gives them, the case directory written as `<case>`.
//! `R7_COMPAT_WRITE=1` writes what differs into the cases instead of failing.

use std::collections::HashMap;
use std::path::PathBuf;

use r7_core::check::{self, ROUTES_VARIABLE, SERVER_VARIABLE};
use serde_json::Value;

/// Where a regular expression's refusal, or a YAML syntax error, stops being the same: the rest
/// is the engine's own wording.
const INVALID_REGEX: &str = "is not a valid regular expression: ";
const INVALID_YAML: &str = "invalid YAML: ";
const R7_WORDED: [&str; 3] = ["levels deep", "a number longer than", "is a version r7 does not read"];

fn comparable(text: &str) -> String {
    text.lines()
        .map(|line| {
            if let Some(at) = line.find(INVALID_REGEX) {
                return line[..at + INVALID_REGEX.len()].to_owned();
            }
            match line.find(INVALID_YAML) {
                Some(at) if !R7_WORDED.iter().any(|w| line.contains(w)) => line[..at + INVALID_YAML.len()].to_owned(),
                _ => line.to_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Set, a case whose outcome differs gets it written into its `expected.json` instead of
/// failing: for a change of behaviour that is intended, reviewed as the diff it makes.
const WRITE: &str = "R7_COMPAT_WRITE";

/// Puts the outcome in the case's first three members, `exit`, `stdout` and `stderr`, each on
/// its own line as the file has them, and leaves the rest of the file (`effective`) as it is.
fn rewrite(file: &std::path::Path, exit: i32, stdout: &str, stderr: &str) {
    let text = std::fs::read_to_string(file).unwrap();
    let mut lines: Vec<String> = text.split_inclusive('\n').map(str::to_owned).collect();
    let members = [
        ("exit", exit.to_string()),
        ("stdout", serde_json::to_string(stdout).unwrap()),
        ("stderr", serde_json::to_string(stderr).unwrap()),
    ];
    for (n, (name, value)) in members.iter().enumerate() {
        let line = &mut lines[n + 1];
        assert!(
            line.starts_with(&format!("  \"{name}\" : ")),
            "{}: {name} is not on line {}",
            file.display(),
            n + 2
        );
        let comma = if line.trim_end().ends_with(',') { "," } else { "" };
        *line = format!("  \"{name}\" : {value}{comma}\n");
    }
    std::fs::write(file, lines.concat()).unwrap();
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../compat/config")
}

#[test]
fn validate_only_says_what_java_says() {
    let json: Value = serde_json::from_str(&std::fs::read_to_string(root().join("environment.json")).unwrap()).unwrap();
    let base: HashMap<String, String> = json
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
        .collect();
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
    let mut failures = Vec::new();
    let write = std::env::var_os(WRITE).is_some();
    let mut written = Vec::new();
    for dir in &dirs {
        let expected: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("expected.json")).unwrap()).unwrap();
        let case_dir = dir.canonicalize().unwrap().display().to_string();
        let mut env = base.clone();
        env.insert("COMPAT_CASE_DIR".to_owned(), case_dir.clone());
        let lookup = |name: &str| env.get(name).cloned();
        let mut files = HashMap::new();
        files.insert(ROUTES_VARIABLE, format!("{case_dir}/routes.yaml"));
        if dir.join("server.yaml").exists() {
            files.insert(SERVER_VARIABLE, format!("{case_dir}/server.yaml"));
        }
        let outcome = check::run(&|name: &str| files.get(name).cloned(), &lookup);
        let got = (
            i64::from(outcome.status),
            outcome.out.replace(&case_dir, "<case>"),
            comparable(&outcome.err.replace(&case_dir, "<case>")),
        );
        let want = (
            expected["exit"].as_i64().unwrap(),
            expected["stdout"].as_str().unwrap().to_owned(),
            comparable(expected["stderr"].as_str().unwrap()),
        );
        if got != want {
            let name = dir.file_name().unwrap().to_string_lossy();
            if write {
                let err = outcome.err.replace(&case_dir, "<case>");
                rewrite(&dir.join("expected.json"), outcome.status, &got.1, &err);
                written.push(name.into_owned());
            } else {
                failures.push(format!("{name}:\n  got  {got:?}\n  want {want:?}"));
            }
        }
    }
    println!("{} cases checked", dirs.len());
    if !written.is_empty() {
        println!("{} rewritten: {}", written.len(), written.join(", "));
    }
    assert!(dirs.len() > 300);
    assert!(
        failures.is_empty(),
        "{} of {} differ:\n{}",
        failures.len(),
        dirs.len(),
        failures.join("\n")
    );
}
