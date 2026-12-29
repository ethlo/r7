//! The cases in `compat/rfc`, each written from a sentence of RFC 9110 or RFC 9112
//! (`compat/README.md`), run against a gateway in front of a recording upstream.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use r7_server::reload::Gateway;
use r7_server::runtime::{Runtime, Shared};
use serde::Deserialize;

const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Section {
    rule: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    name: String,
    level: Level,
    request: String,
    /// The upstream's answer to every request or to each in turn, a plain 200 unless given
    upstream: Option<Each<String>>,
    /// The status of the answer, or of each in turn
    status: Each<u16>,
    /// The body of each answer
    bodies: Option<Vec<String>>,
    /// Whether the connection ends after the last answer
    #[serde(default)]
    closes: bool,
    /// Lines the upstream request has, each the only one of its name, and texts it has nowhere
    #[serde(default)]
    upstream_has: Vec<String>,
    #[serde(default)]
    upstream_lacks: Vec<String>,
    /// The same of the first answer's head
    #[serde(default)]
    answer_has: Vec<String>,
    #[serde(default)]
    answer_lacks: Vec<String>,
    upstream_connections: Option<usize>,
    /// The request lines that reached the upstream, once the client has heard nothing for a while
    upstream_requests: Option<Vec<String>>,
    /// The body of each request that reached the upstream
    upstream_bodies: Option<Vec<String>>,
    /// What the RFC asks and why r7 does otherwise on purpose: the case says what r7 does
    #[serde(rename = "deviation")]
    _deviation: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Each<T> {
    One(T),
    Many(Vec<T>),
}

impl<T> Each<T> {
    fn all(&self) -> &[T] {
        match self {
            Each::One(one) => std::slice::from_ref(one),
            Each::Many(many) => many,
        }
    }
}

#[derive(Deserialize, Debug, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Level {
    Must,
    Should,
    May,
}

/// One character per byte, both ways.
fn bytes(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| u8::try_from(u32::from(c)).expect("a byte"))
        .collect()
}

fn text(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

#[derive(Default)]
struct Seen {
    /// What to answer each request with, the last to all that follow
    answers: Vec<Vec<u8>>,
    requests: Vec<String>,
    bodies: Vec<String>,
    connections: usize,
}

/// Records every request head and answers it as the running case says.
fn upstream(seen: Arc<Mutex<Seen>>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bound");
    let address = listener.local_addr().expect("bound");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.expect("accepted");
            seen.lock().unwrap().connections += 1;
            let seen = seen.clone();
            std::thread::spawn(move || {
                let mut unread = Vec::new();
                while let Some((head, body)) = request(&mut stream, &mut unread) {
                    let answer = {
                        let mut seen = seen.lock().unwrap();
                        let at = seen.requests.len().min(seen.answers.len() - 1);
                        seen.requests.push(head);
                        seen.bodies.push(body);
                        seen.answers[at].clone()
                    };
                    if stream.write_all(&answer).is_err() {
                        return;
                    }
                }
            });
        }
    });
    address
}

/// The next request's head and body.
fn request(stream: &mut TcpStream, unread: &mut Vec<u8>) -> Option<(String, String)> {
    let head_end = read_until(stream, unread, b"\r\n\r\n")?;
    let head = text(&unread[..head_end]);
    unread.drain(..head_end);
    let lower = head.to_ascii_lowercase();
    let body = if lower.contains("\r\ntransfer-encoding: chunked\r\n") {
        chunks(stream, unread)?
    } else if let Some((_, rest)) = lower.split_once("\r\ncontent-length: ") {
        take(stream, unread, rest.split("\r\n").next()?.parse().ok()?)?
    } else {
        Vec::new()
    };
    Some((head, text(&body)))
}

/// What a chunked body holds, read through its trailers.
fn chunks(stream: &mut TcpStream, unread: &mut Vec<u8>) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let end = read_until(stream, unread, b"\r\n")?;
        let line = text(&unread[..end - 2]);
        unread.drain(..end);
        let size = line
            .split_once(';')
            .map_or(line.as_str(), |(size, _)| size.trim_end_matches([' ', '\t']));
        if !size.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let size = usize::from_str_radix(size, 16).ok()?;
        if size == 0 {
            break;
        }
        body.extend(take(stream, unread, size)?);
        if take(stream, unread, 2)? != b"\r\n" {
            return None;
        }
    }
    while read_until(stream, unread, b"\r\n").map(|end| unread.drain(..end).len())? > 2 {}
    Some(body)
}

fn read_until(stream: &mut TcpStream, unread: &mut Vec<u8>, end: &[u8]) -> Option<usize> {
    loop {
        if let Some(at) = unread.windows(end.len()).position(|w| w == end) {
            return Some(at + end.len());
        }
        read_more(stream, unread)?;
    }
}

fn read_more(stream: &mut TcpStream, into: &mut Vec<u8>) -> Option<()> {
    let mut buffer = [0; 4096];
    match stream.read(&mut buffer) {
        Ok(0) | Err(_) => None,
        Ok(n) => {
            into.extend_from_slice(&buffer[..n]);
            Some(())
        }
    }
}

struct Answer {
    status: u16,
    head: String,
    body: String,
}

/// The next answer, `None` when it does not come whole.
fn answer(client: &mut TcpStream, unread: &mut Vec<u8>, to_head: bool) -> Option<Answer> {
    let end = read_until(client, unread, b"\r\n\r\n")?;
    let head = text(&unread[..end - 4]);
    unread.drain(..end);
    let status = head.strip_prefix("HTTP/1.")?.get(2..5)?.parse().ok()?;
    let field = |name: &str| {
        head.split("\r\n")
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim().to_ascii_lowercase())
    };
    let mut body = Vec::new();
    if status < 200 || matches!(status, 204 | 304) || to_head {
        // Ends with its head
    } else if field("Transfer-Encoding").is_some_and(|coding| coding == "chunked") {
        body = chunks(client, unread)?;
    } else if let Some(length) = field("Content-Length") {
        body = take(client, unread, length.parse().ok()?)?;
    } else {
        // Whole only when the connection ends
        client.read_to_end(unread).ok()?;
        body.append(unread);
    }
    Some(Answer {
        status,
        head,
        body: text(&body),
    })
}

fn take(stream: &mut TcpStream, unread: &mut Vec<u8>, length: usize) -> Option<Vec<u8>> {
    while unread.len() < length {
        read_more(stream, unread)?;
    }
    Some(unread.drain(..length).collect())
}

/// Whether the other side ends the connection, with nothing more sent on it.
fn ends(client: &mut TcpStream) -> bool {
    match client.read(&mut [0]) {
        Ok(n) => n == 0,
        Err(e) => e.kind() == std::io::ErrorKind::ConnectionReset,
    }
}

/// The answers, as many as the case expects or until one does not come, and what else is wrong.
fn send(gateway: SocketAddr, case: &Case) -> (Vec<Answer>, Vec<String>) {
    let mut client = TcpStream::connect(gateway).expect("connected");
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a timeout");
    client.write_all(&bytes(&case.request)).expect("sent");
    // A body may stand right before the method
    let mut to_head = case.request.split("\r\n").filter_map(|line| {
        let target = line.strip_suffix(" HTTP/1.1")?;
        Some(target.split(' ').next()?.ends_with("HEAD"))
    });
    let mut head = to_head.next().unwrap_or(false);
    let mut unread = Vec::new();
    let mut answers = Vec::new();
    for _ in case.status.all() {
        let Some(answer) = answer(&mut client, &mut unread, head) else {
            break;
        };
        // An interim answer is to the same request as the next one
        if answer.status >= 200 {
            head = to_head.next().unwrap_or(false);
        }
        answers.push(answer);
    }
    let mut problems = Vec::new();
    if case.closes && unread.is_empty() && !ends(&mut client) {
        problems.push("the connection stays open, or more came on it".to_owned());
    }
    // What should not come would come by now; a request that should not go on takes longer to
    let quiet = if case.upstream_requests.is_some() { 200 } else { 20 };
    client
        .set_read_timeout(Some(Duration::from_millis(quiet)))
        .expect("a timeout");
    if unread.is_empty() {
        let _ = read_more(&mut client, &mut unread);
    }
    if !unread.is_empty() {
        problems.push(format!("more came after the answers: {:?}", text(&unread)));
    }
    (answers, problems)
}

/// What of the case does not hold.
fn problems(case: &Case, answers: &[Answer], seen: &Seen) -> Vec<String> {
    let mut problems = Vec::new();
    let expected = case.status.all();
    let statuses: Vec<u16> = answers.iter().map(|a| a.status).collect();
    if statuses != expected {
        problems.push(format!("answered {statuses:?}, expected {expected:?}"));
    }
    if let Some(expected) = &case.bodies {
        let bodies: Vec<&str> = answers.iter().map(|a| a.body.as_str()).collect();
        if bodies != *expected {
            problems.push(format!("answered the bodies {bodies:?}, expected {expected:?}"));
        }
    }
    if expected.iter().all(|status| matches!(status, 400 | 404)) && !seen.requests.is_empty() {
        problems.push(format!("reached the upstream: {:?}", seen.requests));
    }
    let answer = answers.first().map_or("", |a| a.head.as_str());
    let request = seen.requests.first().map_or("", String::as_str);
    for (what, head, has, lacks) in [
        ("upstream request", request, &case.upstream_has, &case.upstream_lacks),
        ("answer", answer, &case.answer_has, &case.answer_lacks),
    ] {
        for line in has {
            let name = |l: &str| l.split(':').next().map(str::to_ascii_lowercase);
            let of_that_name: Vec<&str> = head.split("\r\n").filter(|l| name(l) == name(line)).collect();
            if !matches!(of_that_name[..], [only] if only.eq_ignore_ascii_case(line)) {
                problems.push(format!("the {what} has {of_that_name:?}, expected {line:?}"));
            }
        }
        for part in lacks {
            if head.is_empty() || head.to_ascii_lowercase().contains(&part.to_ascii_lowercase()) {
                problems.push(format!("the {what} has {part:?}: {head:?}"));
            }
        }
    }
    if let Some(expected) = &case.upstream_requests {
        let lines: Vec<&str> = seen.requests.iter().filter_map(|r| r.split("\r\n").next()).collect();
        if lines != *expected {
            problems.push(format!("the upstream got {lines:?}, expected {expected:?}"));
        }
    }
    if let Some(expected) = &case.upstream_bodies
        && seen.bodies != *expected
    {
        problems.push(format!(
            "the upstream got the bodies {:?}, expected {expected:?}",
            seen.bodies
        ));
    }
    if let Some(connections) = case.upstream_connections
        && seen.connections != connections
    {
        problems.push(format!(
            "{} upstream connections, expected {connections}",
            seen.connections
        ));
    }
    problems
}

/// A gateway of its own for each case, which ends with the process.
fn gateway(routes: &str) -> SocketAddr {
    let env = |name: &str| (name == "R7_FINGERPRINT_KEY").then(|| "only-for-this-test-and-long-enough".to_owned());
    let config = r7_config::server::load("server.yaml".as_ref(), Some(""), &env).expect("server.yaml");
    let snapshot = r7_core::build::build_from("routes.yaml".as_ref(), routes, &env).expect("routes.yaml");
    let gateway = Gateway::new(Runtime::new(&config, &snapshot, Shared::default()).expect("the routes start"));
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    listener.set_nonblocking(true).expect("non-blocking");
    let address = listener.local_addr().expect("bound");
    std::thread::spawn(move || {
        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        tokio.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("registered");
            r7_server::server::serve_gateway(listener, gateway)
                .await
                .expect("served");
        });
    });
    address
}

#[test]
fn rfc_cases() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../compat/rfc");
    let routes = std::fs::read_to_string(dir.join("routes.yaml")).expect("routes.yaml");
    let served = std::env::temp_dir().join(format!("r7-rfc-cases-{}", std::process::id()));
    std::fs::create_dir_all(&served).expect("a directory");
    let file = std::fs::File::create(served.join("file.txt")).expect("a file");
    (&file).write_all(b"0123456789abcdef").expect("written");
    file.set_modified(UNIX_EPOCH + Duration::from_secs(1_767_225_600))
        .expect("dated");
    let routes = routes.replace("{files}", served.to_str().expect("a path"));
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("compat/rfc")
        .map(|entry| entry.expect("an entry").path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    assert!(!files.is_empty());
    let mut failures = Vec::new();
    for file in files {
        let section: Section = serde_json::from_str(&std::fs::read_to_string(&file).expect("read"))
            .unwrap_or_else(|e| panic!("{e}: {file:?}"));
        for case in &section.cases {
            let given = !case.status.all().is_empty() && case.upstream.as_ref().is_none_or(|u| !u.all().is_empty());
            assert!(given, "{file:?}: {} has an empty list", case.name);
            // A gateway and an upstream each, so that no connection of another case is left over
            let seen = Arc::new(Mutex::new(Seen {
                answers: match &case.upstream {
                    Some(answers) => answers.all().iter().map(|a| bytes(a)).collect(),
                    None => vec![bytes(OK)],
                },
                ..Seen::default()
            }));
            let upstream = upstream(seen.clone());
            let gateway = gateway(&routes.replace("{upstream}", &upstream.to_string()));
            let (answers, mut wrong) = send(gateway, case);
            wrong.extend(problems(case, &answers, &seen.lock().unwrap()));
            let name = format!(
                "{}: {} ({:?})",
                file.file_name().unwrap().display(),
                case.name,
                case.level
            );
            if !wrong.is_empty() {
                failures.push(format!("{name}\n  {}\n  {}", wrong.join("\n  "), section.rule));
            }
        }
    }
    std::fs::remove_dir_all(&served).expect("removed");
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}
