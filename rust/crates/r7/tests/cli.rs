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
fn no_arguments_without_a_routes_file_exit_1() {
    let dir = scratch("none");
    let out = r7(&[], &dir, &[KEY]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).starts_with("No routes file at "),
        "{}",
        text(&out.stderr)
    );
}

/// The gateway as a process of its own, once it says it listens.
struct Serving {
    child: std::process::Child,
    port: u16,
    dir: PathBuf,
}

fn serve(name: &str) -> Serving {
    let dir = scratch(name);
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    std::fs::write(
        dir.join("routes.yaml"),
        "routes:\n  - id: hello\n    match:\n      - PathPrefix:\n          prefix: /\n    filters:\n      - ReturnResponse:\n          status: 200\n          body: hello\n    journal:\n      response:\n        level: METADATA\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("server.yaml"),
        format!("server:\n  host: 127.0.0.1\n  port: {port}\nstorage:\n  work_dir: {0}/journal\n  shard_count: 1\n  shard_size: 1MB\n", dir.display()),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_r7"))
        .current_dir(&dir)
        .env_clear()
        .env(KEY.0, KEY.1)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Until it says it listens, and not until the port answers: a process another test is
    // starting may still hold the socket that found the port free, and answer with a reset
    let (listening, told) = std::sync::mpsc::channel();
    let stderr = child.stderr.take().unwrap();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::BufReader::new(stderr).lines().map_while(Result::ok) {
            if line.contains("listening on") {
                let _ = listening.send(());
            }
        }
    });
    if let Err(e) = told.recv_timeout(std::time::Duration::from_secs(10)) {
        let _ = child.kill();
        panic!("the gateway did not listen: {e}");
    }
    Serving { child, port, dir }
}

impl Serving {
    fn get(&self) -> String {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: a.example\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn no_arguments_serve_the_routes() {
    let response = serve("serve").get();
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
    assert!(response.ends_with("\r\n\r\nhello"), "{response}");
}

#[test]
fn a_signal_stops_it_with_the_journal_sealed() {
    for (signal, status) in [("TERM", 143), ("INT", 130)] {
        let mut gateway = serve(&format!("signal-{signal}"));
        gateway.get();
        let pid = gateway.child.id().to_string();
        assert!(
            Command::new("kill")
                .args(["-s", signal, &pid])
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(gateway.child.wait().unwrap().code(), Some(status));
        let files: Vec<String> = std::fs::read_dir(gateway.dir.join("journal"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        let ending = |extension: &str| files.iter().filter(|f| f.ends_with(extension)).count();
        assert_eq!((ending(".r7f"), ending(".flux")), (1, 0), "{files:?}");
    }
}
