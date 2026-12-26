//! The `r7` binary as a shell runs it: arguments, the environment, and exit statuses, as Java's
//! `R7Helidon.command` gives them.

use std::path::PathBuf;
use std::process::{Command, Output};

const USAGE: &str = "Usage: r7 [--validate-only]\n  --validate-only  load and validate routes.yaml and server.yaml as at startup, then exit: 0 if valid, 1 if not\n";

fn r7(args: &[&str], dir: &std::path::Path, env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_r7"));
    command.args(args).current_dir(dir).env_clear();
    for (k, v) in env {
        command.env(k, v);
    }
    command.output().unwrap()
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("r7-cli-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const ROUTES: &str = "routes:\n  - id: a\n    match:\n      - PathPrefix:\n          prefix: /\n    upstream:\n      targets:\n        - url: http://127.0.0.1:9\n";
const KEY: (&str, &str) = ("R7_FINGERPRINT_KEY", "abcdefghijklmnopqrstuvwxyz0123456789");

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn a_valid_configuration_exits_0() {
    let dir = scratch("valid");
    std::fs::write(dir.join("routes.yaml"), ROUTES).unwrap();
    let out = r7(&["--validate-only"], &dir, &[KEY]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "routes.yaml OK, with the built-in server defaults (no server.yaml)\n"
    );
    assert!(out.stderr.is_empty());
}

#[test]
fn an_invalid_configuration_exits_1() {
    let dir = scratch("invalid");
    std::fs::write(dir.join("routes.yaml"), ROUTES.replace("PathPrefix", "PathPrefx")).unwrap();
    let out = r7(&["--validate-only"], &dir, &[KEY]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(text(&out.stderr).starts_with("routes.yaml:"), "{}", text(&out.stderr));
}

#[test]
fn the_files_are_named_by_the_environment() {
    let dir = scratch("named");
    std::fs::write(dir.join("mine.yaml"), ROUTES).unwrap();
    let routes = dir.join("mine.yaml").display().to_string();
    let out = r7(
        &["--validate-only"],
        &std::env::temp_dir(),
        &[KEY, ("R7_ROUTES_CONFIG", &routes)],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let missing = dir.join("absent.yaml").display().to_string();
    let out = r7(
        &["--validate-only"],
        &dir,
        &[KEY, ("R7_ROUTES_CONFIG", &routes), ("R7_SERVER_CONFIG", &missing)],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).starts_with(&format!("R7_SERVER_CONFIG names {missing}, which is not a file.")));
}

#[test]
fn other_arguments_exit_2_with_the_usage() {
    let dir = scratch("usage");
    for args in [vec!["--x"], vec!["--validate-only", "extra"], vec!["--VALIDATE-ONLY"]] {
        let out = r7(&args, &dir, &[]);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert_eq!(
            text(&out.stderr),
            format!("Unknown arguments: {}\n{USAGE}", args.join(" "))
        );
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn no_arguments_exit_2_until_the_gateway_runs() {
    let out = r7(&[], &scratch("none"), &[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).starts_with(USAGE));
}
