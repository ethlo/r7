//! The `r7` binary as a shell runs it: arguments, the environment, and exit statuses, as Java's
//! `R7Helidon.command` gives them.

use std::path::PathBuf;
use std::process::{Command, Output};

const USAGE: &str = "\
Usage: r7 [tail] [--validate-only]
  Runs the gateway, by routes.yaml and server.yaml.
  tail             run the tailer instead, by tailer.yaml: it turns the gateway's journal into WARC files and JSON lines
  --validate-only  load and validate the files as at startup, then exit: 0 if valid, 1 if not
";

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
fn what_a_start_refuses_the_check_refuses_with_the_same_words() {
    let dir = scratch("as-startup");
    std::fs::write(dir.join("routes.yaml"), ROUTES).unwrap();
    std::fs::write(dir.join("tailer.yaml"), "journal_dir: .\n").unwrap();
    let server = |text: &str| std::fs::write(dir.join("server.yaml"), text).unwrap();
    let refused = |mode: &[&str], env: &[(&str, &str)]| {
        let check = r7(&[mode, &["--validate-only"]].concat(), &dir, env);
        let start = r7(mode, &dir, env);
        assert_eq!(check.status.code(), Some(1), "{env:?}: {}", text(&check.stdout));
        assert_eq!(start.status.code(), Some(1), "{env:?}: {}", text(&start.stderr));
        // The start may have logged a warning before it stops
        assert!(
            text(&start.stderr).ends_with(&text(&check.stderr)),
            "{env:?}:\n{}\n{}",
            text(&check.stderr),
            text(&start.stderr)
        );
    };
    server("");
    refused(&[], &[KEY, ("R7_LOG", "loud")]);
    refused(&[], &[KEY, ("SSL_CERT_FILE", "/nowhere/ca.pem")]);
    refused(&[], &[KEY, ("R7_MANAGEMENT_HOST", "0.0.0.0:9")]);
    refused(&["tail"], &[("R7_LOG", "loud")]);
    for settings in [
        "http: {enable_http2: true}",
        "server: {port: 18888}",
        "server: {host: '*'}",
        "storage: {work_dir: ''}",
    ] {
        server(settings);
        refused(&[], &[KEY]);
    }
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
    for args in [
        vec!["--x"],
        vec!["--validate-only", "extra"],
        vec!["--VALIDATE-ONLY"],
        vec!["tail", "extra"],
        vec!["--validate-only", "tail"],
    ] {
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
    management: u16,
    dir: PathBuf,
    /// What it has logged.
    log: std::sync::Arc<std::sync::Mutex<String>>,
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn serve(name: &str) -> Serving {
    serve_behind(name, "")
}

/// `filters`: before the one that answers.
fn serve_behind(name: &str, filters: &str) -> Serving {
    serve_with(name, filters, "")
}

/// `storage`: more settings of it.
fn serve_with(name: &str, filters: &str, storage: &str) -> Serving {
    let dir = scratch(name);
    let (port, management) = (free_port(), free_port());
    std::fs::write(
        dir.join("routes.yaml"),
        format!("routes:\n  - id: hello\n    match:\n      - PathPrefix:\n          prefix: /\n    filters:\n{filters}      - ReturnResponse:\n          status: 200\n          body: hello\n    journal:\n      response:\n        level: METADATA\n"),
    )
    .unwrap();
    std::fs::write(
        dir.join("server.yaml"),
        format!("server:\n  host: 127.0.0.1\n  port: {port}\nmanagement:\n  port: {management}\nstorage:\n  work_dir: {0}/journal\n  shard_count: 1\n  shard_size: 1MB\n{storage}", dir.display()),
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
    let log = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let kept = log.clone();
    let stderr = child.stderr.take().unwrap();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::BufReader::new(stderr).lines().map_while(Result::ok) {
            let started = line.contains("listening on");
            *kept.lock().unwrap() += &(line + "\n");
            if started {
                let _ = listening.send(());
            }
        }
    });
    if let Err(e) = told.recv_timeout(std::time::Duration::from_secs(10)) {
        let _ = child.kill();
        panic!("the gateway did not listen: {e}");
    }
    Serving {
        child,
        port,
        management,
        dir,
        log,
    }
}

impl Serving {
    fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    fn get(&self) -> String {
        ask(self.port, "GET / HTTP/1.1\r\nHost: a.example")
    }
}

/// Whether `response`'s head has a field `name` (in any case: the gateway writes names in lower
/// case) whose value starts with `value`.
fn has_field(response: &str, name: &str, value: &str) -> bool {
    let head = response.split("\r\n\r\n").next().unwrap_or_default();
    head.split("\r\n").skip(1).any(|line| {
        line.split_once(": ")
            .is_some_and(|(n, v)| n.eq_ignore_ascii_case(name) && v.starts_with(value))
    })
}

/// The answer to a request whose line and headers `head` has.
fn ask(port: u16, head: &str) -> String {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .write_all(format!("{head}\r\nConnection: close\r\n\r\n").as_bytes())
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

impl Serving {
    fn signal(&self, name: &str) {
        let pid = self.child.id().to_string();
        assert!(
            Command::new("kill")
                .args(["-s", name, &pid])
                .status()
                .unwrap()
                .success()
        );
    }

    fn assert_sealed(&self) {
        let files: Vec<String> = std::fs::read_dir(self.dir.join("journal"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        let ending = |extension: &str| files.iter().filter(|f| f.ends_with(extension)).count();
        assert_eq!((ending(".r7f"), ending(".flux")), (1, 0), "{files:?}");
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
fn the_management_port_answers_beside_it() {
    let gateway = serve("management");
    gateway.get();
    let ask = |head: &str| ask(gateway.management, head);
    let page = ask("GET / HTTP/1.1\r\nHost: localhost");
    assert!(page.starts_with("HTTP/1.1 200 OK\r\n"), "{page}");
    for (name, value) in [
        ("Cache-Control", "no-store"),
        ("X-Content-Type-Options", "nosniff"),
        ("X-Frame-Options", "DENY"),
        ("Referrer-Policy", "no-referrer"),
        ("Content-Security-Policy", "default-src 'none'; script-src 'sha256-"),
        ("Content-Type", "text/html; charset=utf-8"),
    ] {
        assert!(has_field(&page, name, value), "{name}: {value}");
    }
    assert!(page.contains("<script>"));
    let head = ask("HEAD / HTTP/1.1\r\nHost: localhost");
    assert!(
        head.starts_with("HTTP/1.1 200 OK\r\n") && head.ends_with("\r\n\r\n"),
        "{head}"
    );
    let refused = ask("POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0");
    assert!(refused.starts_with("HTTP/1.1 405 "), "{refused}");
    assert!(has_field(&refused, "Allow", "GET, HEAD"), "{refused}");
    let rebound = ask("GET /metrics HTTP/1.1\r\nHost: evil.example.com");
    assert!(rebound.starts_with("HTTP/1.1 421 "), "{rebound}");
    for path in ["/health", "/ready"] {
        let health = ask(&format!("GET {path} HTTP/1.1\r\nHost: localhost"));
        assert!(health.starts_with("HTTP/1.1 200 OK\r\n"), "{health}");
        assert!(
            health.ends_with("{\"status\":\"UP\",\"health\":\"OK\",\"problems\":[]}"),
            "{health}"
        );
    }
    // The next report has the request in it
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        let answer = ask("GET / HTTP/1.1\r\nHost: localhost\r\nAccept: application/json");
        let status: serde_json::Value = serde_json::from_str(answer.split_once("\r\n\r\n").unwrap().1).unwrap();
        if status["connector_statistics"]["request_count"] == 1 {
            break status;
        }
        assert!(std::time::Instant::now() < deadline, "{status}");
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    assert_eq!(status["system"]["configuration"]["server"]["port"], gateway.port);
    assert!(
        status["journaling"]["shards"][0]["bytes_placed"].as_u64() > Some(0),
        "{status}"
    );
    let metrics = ask("GET /metrics HTTP/1.1\r\nHost: 127.0.0.1");
    assert!(
        has_field(&metrics, "Content-Type", "text/plain; version=0.0.4; charset=utf-8"),
        "{metrics}"
    );
    assert!(metrics.contains("\nr7_gateway_health 0\n"), "{metrics}");
}

#[test]
fn what_is_older_than_the_ttl_is_deleted_at_once() {
    let journal = scratch("retention").join("journal");
    std::fs::create_dir_all(&journal).unwrap();
    let expired = journal.join("shard-0-1000-1-1000-2000.r7f");
    std::fs::write(&expired, "").unwrap();
    let gateway = serve_with("retention", "", "  retention:\n    ttl: 7d\n");
    let log = gateway.log();
    assert!(log.contains(" once older than 7d, read or not"), "{log}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while expired.exists() {
        assert!(std::time::Instant::now() < deadline, "not deleted");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    drop(gateway);
}

#[test]
fn nothing_is_deleted_unless_told_and_that_is_said() {
    let journal = scratch("retention-none").join("journal");
    std::fs::create_dir_all(&journal).unwrap();
    let old = journal.join("shard-0-1000-1-1000-2000.r7f");
    std::fs::write(&old, "").unwrap();
    // It has swept by the time it listens
    let gateway = serve("retention-none");
    assert!(old.exists());
    let log = gateway.log();
    assert!(
        log.contains("WARN") && log.contains("Nothing deletes the journal segments in "),
        "{log}"
    );
}

#[test]
fn what_is_due_later_is_deleted_while_it_runs() {
    let gateway = serve_with("retention-later", "", "  retention:\n    ttl: 1s\n");
    // Twice, as the thread starts with a sweep
    for sequence in [1, 2] {
        let expired = gateway
            .dir
            .join(format!("journal/shard-7-1000-{sequence}-1000-2000.r7f"));
        std::fs::write(&expired, "").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while expired.exists() {
            assert!(std::time::Instant::now() < deadline, "not deleted");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

#[test]
fn a_signal_stops_it_with_the_journal_sealed() {
    for (signal, status) in [("TERM", 143), ("INT", 130)] {
        let mut gateway = serve(&format!("signal-{signal}"));
        gateway.get();
        gateway.signal(signal);
        assert_eq!(gateway.child.wait().unwrap().code(), Some(status));
        gateway.assert_sealed();
    }
}

/// A password check that takes minutes must not keep the journal from being sealed.
#[test]
fn a_stop_does_not_wait_for_blocking_work() {
    use std::io::Write;
    // A hash of "secret" with its cost raised from 4
    let hash = "$2y$22$AsEmuDaPRbhrusg7umS7.uTETPid/I.NLn1aoR7Q2absOf0.cY1WS";
    let mut gateway = serve_behind(
        "blocking",
        &format!("      - BasicAuth: {{realm: Members, users: [\"alice:{hash}\"]}}\n"),
    );
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", gateway.port)).unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: a.example\r\nAuthorization: Basic YWxpY2U6YQ==\r\n\r\n")
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    let stopped = std::time::Instant::now();
    gateway.signal("TERM");
    assert_eq!(gateway.child.wait().unwrap().code(), Some(143));
    assert!(
        stopped.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        stopped.elapsed()
    );
    gateway.assert_sealed();
}
