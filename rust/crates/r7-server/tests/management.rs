//! `compat/management`: the management port's status JSON, metrics and answers, held to what
//! Java's gateway shows of the same configuration after the same requests
//! (`ManagementCompatTest`).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use http_body_util::BodyExt;
use r7_server::management::Management;
use r7_server::reload::Gateway;
use r7_server::report::Fixed;
use r7_server::runtime::{Runtime, Shared};
use serde_json::{Value, json};

fn compat(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../compat/management");
    std::path::absolute(dir).expect("a directory").join(name)
}

fn read(name: &str) -> String {
    std::fs::read_to_string(compat(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// Answers every request with the 200 of Java's recording upstream.
fn upstream() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bound");
    let port = port_of(&listener);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.expect("accepted");
            std::thread::spawn(move || {
                let mut request = Vec::new();
                let mut byte = [0];
                while matches!(stream.read(&mut byte), Ok(1)) {
                    request.push(byte[0]);
                    if request.ends_with(b"\r\n\r\n") {
                        request.clear();
                        let _ = stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\nok");
                    }
                }
            });
        }
    });
    port
}

fn port_of(listener: &TcpListener) -> u16 {
    listener.local_addr().expect("bound").port()
}

fn free_port() -> u16 {
    port_of(&TcpListener::bind("127.0.0.1:0").expect("bound"))
}

struct Running {
    gateway: Arc<Gateway>,
    management: Management,
    /// What stands for each port and directory in the expected files
    tokens: Vec<(String, &'static str)>,
    port: u16,
    dead: u16,
    dir: PathBuf,
}

fn start(name: &str) -> Running {
    start_with(name, |_| {})
}

fn start_with(name: &str, change: impl FnOnce(&mut Fixed)) -> Running {
    let dir = std::env::temp_dir().join(format!("r7-management-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let (port, management_port, upstream, dead) = (port_of(&listener), free_port(), upstream(), free_port());
    let env = |name: &str| match name {
        "COMPAT_GATEWAY_PORT" => Some(port.to_string()),
        "COMPAT_MANAGEMENT_PORT" => Some(management_port.to_string()),
        "COMPAT_UPSTREAM_PORT" => Some(upstream.to_string()),
        "COMPAT_DEAD_PORT" => Some(dead.to_string()),
        "COMPAT_WORK_DIR" => Some(dir.display().to_string()),
        _ => None,
    };
    let (server_file, routes_file) = (compat("server.yaml"), compat("routes.yaml"));
    let config = r7_config::server::load(&server_file, Some(&read("server.yaml")), &env).expect("server.yaml");
    let snapshot = r7_core::build::build_from(&routes_file, &read("routes.yaml"), &env).expect("routes.yaml");
    let shared = Shared::open(&config, &env).expect("the journal opens");
    let gateway = Gateway::new(Runtime::new(&config, &snapshot, shared).expect("the routes start"));
    let mut fixed = Fixed::new(&config, Some(&server_file), &routes_file, SystemTime::now(), &env);
    change(&mut fixed);
    let management = Management::new(gateway.clone(), &config, fixed, &env).expect("the port");
    listener.set_nonblocking(true).expect("non-blocking");
    let served = gateway.clone();
    std::thread::spawn(move || {
        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        tokio.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("registered");
            let _ = r7_server::server::serve_gateway(listener, served).await;
        });
    });
    let files = compat("");
    let tokens = vec![
        (
            files.display().to_string().trim_end_matches('/').to_owned(),
            "<directory>",
        ),
        (dir.display().to_string(), "<work-dir>"),
        (upstream.to_string(), "<upstream-port>"),
        (dead.to_string(), "<dead-port>"),
        (port.to_string(), "<gateway-port>"),
        (management_port.to_string(), "<management-port>"),
    ];
    Running {
        gateway,
        management,
        tokens,
        port,
        dead,
        dir,
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.gateway.stop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Running {
    fn ask(&self, method: &str, path: &str, headers: &[(&str, &str)]) -> (http::response::Parts, String) {
        let mut request = hyper::Request::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let answer = self.management.answer(&request.body(()).expect("a request"));
        let (head, body) = answer.into_parts();
        let tokio = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime");
        let body = tokio.block_on(body.collect()).expect("readable").to_bytes();
        (head, String::from_utf8(body.to_vec()).expect("text"))
    }

    fn status(&self) -> Value {
        self.management.render();
        let (_, body) = self.ask("GET", "/", &[("Accept", "application/json")]);
        serde_json::from_str(&body).expect("JSON")
    }

    fn await_dead_targets_down(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let dead = format!("http://127.0.0.1:{}", self.dead);
        loop {
            let health = &self.status()["upstream_health"];
            if health["all-down"][&dead] == false && health["half-down"][&dead] == false {
                return;
            }
            assert!(Instant::now() < deadline, "the dead targets are not found: {health}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn send(&self, request: &str) {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).expect("connected");
        let head =
            format!("{request} HTTP/1.1\r\nHost: api.example.com\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        stream.write_all(head.as_bytes()).expect("sent");
        stream.read_to_end(&mut Vec::new()).expect("answered");
    }

    fn tokens(&self, text: &str) -> String {
        self.tokens.iter().fold(text.to_owned(), |text, (value, token)| {
            // The numbers of the listeners' ports are texts in the expected files
            let bare = format!(": {value},");
            text.replace(&bare, &format!(": \"{token}\",")).replace(value, token)
        })
    }
}

/// Java's `ManagementCompatTest.TOKENS`: what differs between runs or gateways, by name.
const TOKENS: [(&str, &str); 13] = [
    ("rendered_at", "<time>"),
    ("started_at", "<time>"),
    ("loaded_at", "<time>"),
    ("last_active", "<time>"),
    ("uptime", "<duration>"),
    ("average_latency", "<duration>"),
    ("processing_time_nanos", "<number>"),
    ("max_processing_time_nanos", "<number>"),
    ("available_space", "<number>"),
    ("bytes_placed", "<number>"),
    ("journal_storage_bytes", "<number>"),
    ("latency", "<latencies>"),
    ("memory", "<memory>"),
];

fn replace_differing(node: &mut Value) {
    match node {
        Value::Object(fields) => {
            for (name, value) in fields {
                match TOKENS.iter().find(|(token, _)| token == name) {
                    Some((_, token)) if !value.is_null() => *value = json!(token),
                    _ => replace_differing(value),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(replace_differing),
        Value::String(text) => {
            // A moment in a problem's detail
            if let Some(at) = text.find("since 2") {
                text.replace_range(at + 6.., "<time>");
            }
        }
        _ => {}
    }
}

/// Takes out what only the Rust gateway has: the reaper's work, which a Java one leaves to the reaper.
fn take_retention(status: &mut Value) -> Vec<Value> {
    let system = &mut status["system"];
    let mut taken: Vec<Value> = ["configuration", "configuration_defaults"]
        .iter_mut()
        .filter_map(|of| system[*of]["storage"].as_object_mut()?.shift_remove("retention"))
        .collect();
    taken.extend(
        status["journaling"]
            .as_object_mut()
            .and_then(|j| j.shift_remove("retention")),
    );
    taken
}

fn normalised(mut status: Value) -> Value {
    status["system"]["version"] = json!("<version>");
    status["system"]["configuration_defaults"]["storage"]["shard_count"] = json!("<processors>");
    for route in status["route_metrics"].as_array_mut().expect("routes") {
        for (name, series) in route["sparkline_data"].as_object_mut().expect("a sparkline") {
            if name != "metadata" {
                // Java leaves the size of what is not a list at 0
                *series = json!(series.as_array().map_or(0, Vec::len));
            }
        }
    }
    replace_differing(&mut status);
    status
}

/// Nothing is deleted that was not read, so a tailer that stops fills the disk in the end.
#[test]
fn a_disk_that_is_filling_up_is_told_before_it_is_full() {
    let gateway = start_with("disk", |fixed| fixed.journal_needs = u64::MAX);
    let status = gateway.status();
    let problems = status["health"]["problems"].as_array().expect("problems");
    let journal = problems.iter().find(|p| p["component"] == "journal").expect("told");
    assert_eq!(journal["health"], "WARN");
    let detail = journal["detail"].as_str().expect("a text");
    assert!(
        detail.starts_with("Journal disk has ")
            && detail
                .ends_with(" free, less than two more segments per shard (16.0 EB); journaling stops when it is full"),
        "{detail}"
    );
}

#[test]
fn status_and_metrics_are_java_s_after_the_same_requests() {
    let gateway = start("status");
    gateway.await_dead_targets_down();
    read("requests.txt").lines().for_each(|request| gateway.send(request));
    // The last exchange completes after its answer has gone out
    std::thread::sleep(Duration::from_millis(200));
    let mut status = gateway.status();
    let settings = json!({"ttl": null, "tailers": [], "min_age": "1h"});
    let mut retention = take_retention(&mut status);
    let last_sweep = retention[2]["last_sweep"].take();
    assert!(
        last_sweep.is_string(),
        "it swept before the journal opened: {last_sweep}"
    );
    let swept = json!({"last_sweep": null, "segments_deleted": 0, "problem": null});
    assert_eq!(retention, [settings.clone(), settings, swept]);
    let status = normalised(status);
    let expected: Value = serde_json::from_str(&read("expected-status.json")).expect("JSON");
    let pretty = |value: &Value| serde_json::to_string_pretty(value).expect("JSON");
    // As text, so that what the dashboard lists comes in the same order too
    assert_same(&pretty(&expected), &gateway.tokens(&pretty(&status)));

    let (_, metrics) = gateway.ask("GET", "/metrics", &[]);
    let series_of = |line: &str| line.split(['{', ' ']).next().unwrap_or_default().to_owned();
    let about = |line: &str| {
        let help = line.strip_prefix("# HELP ").or(line.strip_prefix("# TYPE "));
        series_of(help.unwrap_or(line))
    };
    let expected = read("expected-metrics.txt");
    let numbers: Vec<String> = expected
        .lines()
        .filter(|line| line.ends_with(" <number>"))
        .map(series_of)
        .collect();
    let metrics: Vec<String> = metrics
        .lines()
        .filter(|line| !["r7_process_resident_bytes", "r7_journal_segments_deleted_total"].contains(&&*about(line)))
        .map(|line| match line.rsplit_once(' ') {
            Some((_, _)) if line.starts_with("r7_info{") => "r7_info{version=\"<version>\"} 1".to_owned(),
            Some((series, _)) if numbers.contains(&series_of(line)) => format!("{series} <number>"),
            _ => line.to_owned(),
        })
        .collect();
    // What only a JVM has
    let of_a_jvm = |line: &&str| about(line).starts_with("r7_jvm_");
    let expected: Vec<&str> = expected.lines().filter(|line| !of_a_jvm(line)).collect();
    assert_same(&expected.join("\n"), &metrics.join("\n"));
}

/// Fails with the first line that differs and those around it.
fn assert_same(expected: &str, actual: &str) {
    let (java, rust): (Vec<&str>, Vec<&str>) = (expected.lines().collect(), actual.lines().collect());
    let differs = (0..java.len().max(rust.len())).find(|i| java.get(*i) != rust.get(*i));
    if let Some(at) = differs {
        let around =
            |lines: &[&str]| lines[at.saturating_sub(6).min(lines.len())..(at + 4).min(lines.len())].join("\n");
        panic!(
            "line {}\n--- Java\n{}\n--- Rust\n{}",
            at + 1,
            around(&java),
            around(&rust)
        );
    }
}

#[test]
fn the_port_answers_as_java_s() {
    let gateway = start("answers");
    let answers: Vec<Value> = serde_json::from_str(&read("expected-answers.json")).expect("JSON");
    assert!(!answers.is_empty());
    for expected in answers {
        let ask = &expected["ask"];
        let text = |name: &str| ask[name].as_str();
        let headers: Vec<(&str, &str)> = [("Host", text("host")), ("Accept", text("accept"))]
            .into_iter()
            .filter_map(|(name, value)| Some((name, value?)))
            .collect();
        let (head, body) = gateway.ask(
            text("method").expect("a method"),
            text("path").expect("a path"),
            &headers,
        );
        let headers: BTreeMap<String, String> = head
            .headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_str().expect("text").to_owned()))
            .collect();
        let expected_headers: BTreeMap<String, String> = expected["headers"]
            .as_object()
            .expect("headers")
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value.as_str().expect("text").to_owned()))
            .collect();
        assert_eq!(expected["status"], head.status.as_u16(), "{ask}");
        assert_eq!(expected["body"], !body.is_empty(), "{ask}");
        for (name, value) in &headers {
            let hash = |v: &str| match (v.find("'sha256-"), v.find("='")) {
                (Some(from), Some(to)) => format!("{}<script>{}", &v[..from], &v[to + 2..]),
                _ => v.to_owned(),
            };
            assert_eq!(expected_headers.get(name), Some(&hash(value)), "{name} of {ask}");
        }
        assert_eq!(headers.len(), expected_headers.len(), "{ask}");
    }
}
