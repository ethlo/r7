//! What a running gateway journals: real requests over sockets, and the segments they leave.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use r7_journal::Journal;
use r7_journal::shard::{BACKLOG, STAGE_SIZE};
use r7_journal_fbs as fbs;
use r7_server::recording::Journaling;
use r7_server::reload::Gateway;
use r7_server::runtime::{Runtime, Shared};

const KEY: &str = "compat-fingerprint-key-of-at-least-32-characters";

/// A gateway on a runtime of its own, stopped as the `r7` binary stops one.
struct Running {
    address: SocketAddr,
    gateway: Arc<Gateway>,
    journal: Arc<Journal>,
    dir: PathBuf,
    serving: std::thread::JoinHandle<()>,
}

fn env(name: &str) -> Option<String> {
    (name == "R7_FINGERPRINT_KEY").then(|| KEY.to_owned())
}

fn config(dir: &std::path::Path) -> r7_config::server::ServerConfig {
    configured(dir, "shard_size: 64KB\n  compression: none")
}

fn configured(dir: &std::path::Path, storage: &str) -> r7_config::server::ServerConfig {
    let server = format!(
        "storage:\n  work_dir: {}\n  shard_count: 1\n  pre_fault: false\n  {storage}\n",
        dir.display()
    );
    r7_config::server::load("server.yaml".as_ref(), Some(&server), &env).expect("server.yaml")
}

fn start(name: &str, routes: &str) -> Running {
    start_with(name, routes, config)
}

fn start_with(name: &str, routes: &str, config: fn(&std::path::Path) -> r7_config::server::ServerConfig) -> Running {
    let dir = std::env::temp_dir().join(format!("r7-gateway-journal-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config = config(&dir);
    let snapshot = r7_core::build::build_from("routes.yaml".as_ref(), routes, &env).expect("routes.yaml");
    let journaling = Journaling::open(&config, &env).expect("the journal opens");
    let journal = journaling.journal.clone();
    let runtime = Runtime::new(
        &config,
        &snapshot,
        Shared {
            journaling: Some(journaling),
            ..Shared::default()
        },
    )
    .expect("the routes start");
    let gateway = Gateway::new(runtime);
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    listener.set_nonblocking(true).expect("non-blocking");
    let address = listener.local_addr().expect("bound");
    let served = gateway.clone();
    let serving = std::thread::spawn(move || {
        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        tokio.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("registered");
            r7_server::server::serve_gateway(listener, served)
                .await
                .expect("served");
        });
    });
    Running {
        address,
        gateway,
        journal,
        dir,
        serving,
    }
}

impl Running {
    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(self.address).expect("connected");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("a timeout");
        stream
    }

    /// One request on a connection of its own: the status and the body of its answer.
    fn send(&self, request: &str) -> (u16, String) {
        let mut stream = self.connect();
        stream.write_all(request.as_bytes()).expect("sent");
        let mut answer = String::new();
        stream.read_to_string(&mut answer).expect("answered");
        let status = answer.split(' ').nth(1).and_then(|s| s.parse().ok()).expect("a status");
        let body = answer.split_once("\r\n\r\n").expect("a head").1.to_owned();
        (status, body)
    }

    fn get(&self, path: &str) -> (u16, String) {
        self.send(&format!(
            "GET {path} HTTP/1.1\r\nHost: api.example.com\r\nConnection: close\r\n\r\n"
        ))
    }

    /// Stops the gateway and reads back what it journaled, one line an event.
    fn stop(self) -> Vec<String> {
        self.gateway.stop();
        self.serving.join().expect("no panic");
        self.journal.close().expect("closed");
        let mut events = Vec::new();
        for segment in r7_journal::sealed_segments(&self.dir).expect("listed") {
            let read = r7_journal::read_segment(&segment).expect("readable");
            assert!(read.scan.integrity.is_empty(), "{:?}", read.scan.integrity);
            events.extend(
                read.records
                    .iter()
                    .flat_map(|r| &r.entries)
                    .map(|e| described(&e.fb, &e.raw)),
            );
        }
        let _ = std::fs::remove_dir_all(&self.dir);
        events
    }
}

fn text(v: Option<fbs::flatbuffers::Vector<'_, u8>>) -> String {
    v.map(|v| v.bytes().iter().map(|&b| char::from(b)).collect())
        .unwrap_or_default()
}

/// An event with what these tests look at; the wire times only as known or not.
fn described(fb: &[u8], raw: &[u8]) -> String {
    use fbs::EventPayload as E;
    let event = fbs::root_as_journal_event(fb).expect("an event");
    let raw = String::from_utf8_lossy(raw).into_owned();
    match event.event_type() {
        E::ClientRequest => format!(
            "client> {}",
            text(event.event_as_client_request().unwrap().start_line())
        ),
        E::UpstreamRequest => format!(
            "upstream> {}",
            text(event.event_as_upstream_request().unwrap().start_line())
        ),
        E::UpstreamResponse => format!(
            "upstream< {}",
            text(event.event_as_upstream_response().unwrap().start_line())
        ),
        E::ClientResponse => format!(
            "client< {}",
            text(event.event_as_client_response().unwrap().start_line())
        ),
        E::RequestBody => format!("request body {raw}"),
        E::ResponseBody => format!("response body {raw}"),
        E::EndExchange => {
            let end = event.event_as_end_exchange().unwrap();
            let mut attributes: Vec<String> = end
                .attributes()
                .into_iter()
                .flatten()
                .map(|a| {
                    let name = text(a.name());
                    let value = text(a.value());
                    // The targets hold the port the test got
                    if name == "gateway.target" {
                        name
                    } else {
                        format!("{name}={value}")
                    }
                })
                .collect();
            attributes.sort();
            assert!(end.client_start() > 0 && end.client_start() <= end.client_end());
            format!(
                "end {} in={} out={} asked={} answered={} ended={} [{}]",
                end.status(),
                end.request_body_bytes(),
                end.response_body_bytes(),
                end.proxy_start() > 0,
                end.proxy_first_byte_received() > 0,
                end.proxy_end() > 0,
                attributes.join(" ")
            )
        }
        other => format!("{other:?}"),
    }
}

/// An upstream that gives each request, head and body, to `answer` along with its connection.
fn upstream(answer: impl Fn(&str, &mut TcpStream) + Send + Sync + 'static) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let port = listener.local_addr().expect("bound").port();
    let asked = Arc::new(AtomicUsize::new(0));
    let (counter, answer) = (asked.clone(), Arc::new(answer));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let (counter, answer) = (counter.clone(), answer.clone());
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().expect("cloned"));
                loop {
                    let mut request = String::new();
                    while !request.ends_with("\r\n\r\n") {
                        if reader.read_line(&mut request).unwrap_or(0) == 0 {
                            return;
                        }
                    }
                    let length = request
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")?
                                .trim()
                                .parse()
                                .ok()
                        })
                        .unwrap_or(0);
                    let mut body = vec![0; length];
                    if reader.read_exact(&mut body).is_err() {
                        return;
                    }
                    request.push_str(&String::from_utf8_lossy(&body));
                    counter.fetch_add(1, Ordering::SeqCst);
                    answer(&request, &mut stream);
                }
            });
        }
    });
    (port, asked)
}

fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
}

fn route(id: &str, port: u16, rest: &str) -> String {
    format!(
        "  - id: {id}\n    match:\n      - PathPrefix: {{prefix: /{id}}}\n    upstream:\n      targets:\n        - url: http://127.0.0.1:{port}\n{rest}"
    )
}

const FULL: &str = "    journal:\n      request: {level: FULL}\n      response: {level: FULL}\n";
const METADATA: &str = "    journal:\n      request: {level: METADATA}\n      response: {level: METADATA}\n";
const ON_5XX: &str = "    journal:\n      on_response:\n        - match:\n            - Status: {include: [5xx]}\n          response: {level: METADATA}\n";

#[test]
fn an_exchange_leaves_the_records_its_route_asks_for() {
    let (port, _) = upstream(|_, stream| respond(stream, "200 OK", "hello"));
    let routes = format!(
        "unrouted:\n  journal:\n    response: {{level: METADATA}}\nroutes:\n{}{}{}{}",
        route("full", port, FULL),
        route("metadata", port, METADATA),
        route("silent", port, ""),
        "  - id: own\n    match:\n      - PathPrefix: {prefix: /own}\n    filters:\n      - ReturnResponse: {status: 200, body: mine}\n    journal:\n      response: {level: METADATA}\n",
    );
    let gateway = start("levels", &routes);
    let post = "POST /full/a?token=s3cret HTTP/1.1\r\nHost: api.example.com\r\nConnection: close\r\nContent-Length: 4\r\n\r\nsent";
    assert_eq!(gateway.send(post), (200, "hello".into()));
    assert_eq!(gateway.get("/metadata/a"), (200, "hello".into()));
    assert_eq!(gateway.get("/silent/a"), (200, "hello".into()));
    assert_eq!(gateway.get("/own/a"), (200, "mine".into()));
    assert_eq!(gateway.get("/nowhere").0, 404);
    assert_eq!(
        gateway.stop(),
        [
            "client> POST /full/a?token=fp:JKmOxm4FP5k HTTP/1.1",
            "request body sent",
            "response body hello",
            "upstream> POST /full/a?token=fp:JKmOxm4FP5k HTTP/1.1",
            "upstream< HTTP/1.1 200 OK",
            "client< HTTP/1.1 200 OK",
            "end 200 in=4 out=5 asked=true answered=true ended=true [gateway.route.id=full gateway.target]",
            "client> GET /metadata/a HTTP/1.1",
            "upstream> GET /metadata/a HTTP/1.1",
            "upstream< HTTP/1.1 200 OK",
            "client< HTTP/1.1 200 OK",
            "end 200 in=0 out=5 asked=true answered=true ended=true [gateway.route.id=metadata gateway.target]",
            "client< HTTP/1.1 200 OK",
            "client> GET /own/a HTTP/1.1",
            "end 200 in=0 out=4 asked=false answered=false ended=false [gateway.route.id=own gateway.shortcircuit.name=ReturnResponse]",
            "client< HTTP/1.1 404 Not Found",
            "client> GET /nowhere HTTP/1.1",
            "end 404 in=0 out=26 asked=false answered=false ended=false [gateway.route.id=<unrouted> gateway.unrouted.reason=no_route]",
        ]
    );
}

#[test]
fn a_request_refused_before_routing_is_on_record() {
    let gateway = start(
        "refused",
        "unrouted:\n  journal:\n    request: {level: METADATA}\n    response: {level: METADATA}\nroutes:\n  - id: any\n    match:\n      - PathPrefix: {prefix: /}\n    filters:\n      - ReturnResponse: {status: 200, body: routed}\n",
    );
    let host = "Host: api.example.com\r\n";
    let long = "x".repeat(20_000);
    let large = 3 << 20;
    let cases = [
        (
            format!("GET /a%zz HTTP/1.1\r\n{host}\r\n"),
            400,
            "GET /a%zz HTTP/1.1",
            "malformed_request",
        ),
        (
            "GET /no-host HTTP/1.0\r\n\r\n".into(),
            400,
            "GET /no-host HTTP/1.0",
            "malformed_request",
        ),
        (
            format!("GET /two HTTP/1.1\r\n{host}{host}\r\n"),
            400,
            "GET /two HTTP/1.1",
            "malformed_request",
        ),
        (
            format!("GET user:secret@h:80 HTTP/1.1\r\n{host}\r\n"),
            400,
            "GET ******@h:80 HTTP/1.1",
            "malformed_request",
        ),
        (
            format!("POST /te HTTP/1.1\r\n{host}Transfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n"),
            501,
            "POST /te HTTP/1.1",
            "transfer_encoding",
        ),
        (
            format!("GET /head HTTP/1.1\r\n{host}X-Long: {long}\r\n\r\n"),
            431,
            "GET /head HTTP/1.1",
            "too_large",
        ),
        (
            format!("CONNECT {long}@h:80 HTTP/1.1\r\n{host}\r\n"),
            414,
            "CONNECT ******@h:80 HTTP/1.1",
            "too_large",
        ),
        (
            format!("POST /body HTTP/1.1\r\n{host}Content-Length: {large}\r\n\r\n"),
            413,
            "POST /body HTTP/1.1",
            "too_large",
        ),
    ];
    let mut expected = Vec::new();
    for (request, status, line, reason) in cases {
        // The gateway closes the connection, though no request asks for that
        let (answered, body) = gateway.send(&request);
        assert_eq!(answered, status, "{line}");
        assert!(!body.is_empty(), "{line}");
        let (protocol, text) = (&line[line.len() - 8..], r7_server::status::reason(status));
        expected.push(format!("client< {protocol} {status} {text}"));
        expected.push(format!("client> {line}"));
        expected.push(format!(
            "end {status} in=0 out={} asked=false answered=false ended=false \
             [gateway.route.id=<unrouted> gateway.unrouted.reason={reason}]",
            body.len()
        ));
    }
    assert_eq!(gateway.stop(), expected);
}

#[test]
fn a_user_in_a_refused_host_is_not_on_record() {
    let gateway = start(
        "refused-host",
        "unrouted:\n  journal:\n    request: {level: HEADERS}\nroutes:\n  - id: any\n    match:\n      - PathPrefix: {prefix: /}\n    filters:\n      - ReturnResponse: {status: 200, body: routed}\n",
    );
    for hosts in [
        "Host: user:secret@h\r\n",
        "Host: h\r\nHost: user:secret@h:80\r\n",
        "Host: user:sec@ret@h\r\n",
    ] {
        assert_eq!(gateway.send(&format!("GET /a HTTP/1.1\r\n{hosts}\r\n")).0, 400);
    }
    gateway.gateway.stop();
    gateway.serving.join().expect("no panic");
    gateway.journal.close().expect("closed");
    let segments = r7_journal::sealed_segments(&gateway.dir).expect("listed");
    let journaled: Vec<u8> = segments
        .iter()
        .flat_map(|segment| std::fs::read(segment).expect("readable"))
        .collect();
    let _ = std::fs::remove_dir_all(&gateway.dir);
    let journaled = String::from_utf8_lossy(&journaled);
    assert_eq!(journaled.matches("******@h").count(), 3);
    assert!(!journaled.contains("user") && !journaled.contains("ret@"));
}

#[test]
fn a_request_header_is_set_and_removed_by_its_exact_name() {
    let (port, _) = upstream(|request, stream| respond(stream, "200 OK", request));
    let filters = "    filters:\n      - SetRequestHeader: {name: X-Tenant, value: a}\n      - RemoveRequestHeader: {name: X-Debug}\n";
    let gateway = start("exact-names", &format!("routes:\n{}", route("to", port, filters)));
    let (status, seen) = gateway.send(
        "GET /to HTTP/1.1\r\nHost: api.example.com\r\nConnection: close\r\nX_Tenant: b\r\nx-tenant: c\r\nX_Debug: 1\r\nx-debug: 1\r\n\r\n",
    );
    assert_eq!(status, 200);
    let seen = seen.to_ascii_lowercase();
    let mut own: Vec<&str> = seen
        .lines()
        .filter(|l| ["x-tenant", "x_", "x-debug"].iter().any(|n| l.starts_with(n)))
        .collect();
    own.sort_unstable();
    assert_eq!(own, ["x-tenant: a", "x_debug: 1", "x_tenant: b"]);
    gateway.stop();
}

/// Closed with bytes still to read, a socket sends a reset and not an end: what a request gets that
/// crosses with the upstream's own close of an idle connection.
#[test]
fn a_pooled_connection_that_is_reset_is_replaced_where_the_request_may_be_repeated() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let port = listener.local_addr().expect("bound").port();
    let opened = Arc::new(AtomicUsize::new(0));
    let reset = Arc::new(AtomicUsize::new(0));
    let counters = (opened.clone(), reset.clone());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.expect("accepted");
            counters.0.fetch_add(1, Ordering::SeqCst);
            let reset = counters.1.clone();
            // One answer a connection; of the next request, only its first byte is read
            std::thread::spawn(move || {
                let mut reader = BufReader::with_capacity(1, stream.try_clone().expect("cloned"));
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    if reader.read_line(&mut request).unwrap_or(0) == 0 {
                        return;
                    }
                }
                respond(&mut stream, "200 OK", "hello");
                // The peek waits for a byte that is left unread
                if matches!(stream.read(&mut [0]), Ok(1)) && matches!(stream.peek(&mut [0]), Ok(1)) {
                    reset.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });
    let gateway = start("reset", &format!("routes:\n{}", route("to", port, "")));
    for _ in 0..5 {
        assert_eq!(gateway.get("/to"), (200, "hello".into()));
    }
    let counts = || (opened.load(Ordering::SeqCst), reset.load(Ordering::SeqCst));
    assert_eq!(counts(), (5, 4));
    // The upstream may have acted on a POST before it closed, and a body has been sent
    let mut resets = 4;
    for request in [
        "POST /to HTTP/1.1\r\nContent-Length: 0",
        "PUT /to HTTP/1.1\r\nContent-Length: 4",
    ] {
        let body = if request.ends_with('4') { "sent" } else { "" };
        let request = format!("{request}\r\nHost: api.example.com\r\nConnection: close\r\n\r\n{body}");
        assert_eq!(gateway.send(&request).0, 502, "{request}");
        resets += 1;
        assert_eq!(counts(), (resets, resets));
        // Leaves a connection for the next one
        assert_eq!(gateway.get("/to").0, 200);
        assert_eq!(counts(), (resets + 1, resets));
    }
    gateway.stop();
}

#[test]
fn connect_has_no_route_and_an_asterisk_stays_under_the_target_url() {
    let (port, asked) = upstream(|request, stream| {
        respond(stream, "200 OK", request.lines().next().unwrap_or_default());
    });
    // A route for any path, as one that only looks at the host is
    let routes = format!(
        "unrouted:\n  journal:\n    request: {{level: METADATA}}\nroutes:\n  - id: any\n    match:\n      - Host: {{hosts: [api.example.com]}}\n    upstream:\n      targets:\n        - url: http://127.0.0.1:{port}/base\n{METADATA}"
    );
    let gateway = start("connect", &routes);
    let rest = "HTTP/1.1\r\nHost: api.example.com\r\nConnection: close\r\n\r\n";
    assert_eq!(gateway.send(&format!("CONNECT api.example.com:443 {rest}")).0, 404);
    assert_eq!(asked.load(Ordering::SeqCst), 0);
    assert_eq!(
        gateway.send(&format!("OPTIONS * {rest}")),
        (200, "OPTIONS /base HTTP/1.1".into())
    );
    let events = gateway.stop();
    assert!(events.contains(&"client> CONNECT api.example.com:443 HTTP/1.1".to_owned()));
    assert!(
        events.contains(&"upstream> OPTIONS /base HTTP/1.1".to_owned()),
        "{events:?}"
    );
}

fn upgrade(gateway: &Running, path: &str) -> TcpStream {
    let mut client = gateway.connect();
    write!(
        client,
        "GET {path} HTTP/1.1\r\nHost: api.example.com\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
    .expect("sent");
    client
}

fn head(stream: &mut TcpStream) -> String {
    let (mut head, mut byte) = (Vec::new(), [0]);
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).expect("a head");
        head.push(byte[0]);
    }
    String::from_utf8(head).expect("text")
}

const SWITCH: &str = "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n";

#[test]
fn a_tunnel_ends_its_record_when_it_closes_or_the_gateway_stops() {
    let (port, _) = upstream(|_, stream| {
        let _ = stream.write_all(SWITCH.as_bytes());
        let mut ping = [0; 4];
        if stream.read_exact(&mut ping).is_ok() {
            let _ = stream.write_all(b"pong!");
        }
    });
    let gateway = start("tunnel", &format!("routes:\n{}", route("ws", port, METADATA)));
    let tunnel = |path: &str| {
        let mut client = upgrade(&gateway, path);
        assert!(head(&mut client).starts_with("HTTP/1.1 101 "));
        client.write_all(b"ping").expect("sent");
        let mut pong = [0; 5];
        client.read_exact(&mut pong).expect("echoed");
        client
    };
    drop(tunnel("/ws/closed"));
    // Its end record is written once the gateway has seen the close
    std::thread::sleep(Duration::from_millis(200));
    let _open = tunnel("/ws/open");
    let ended = "end 101 in=4 out=5 asked=true answered=true ended=false [gateway.route.id=ws gateway.target]";
    let records = |path: &str| {
        vec![
            format!("client> GET {path} HTTP/1.1"),
            format!("upstream> GET {path} HTTP/1.1"),
            "upstream< HTTP/1.1 101 Switching Protocols".to_owned(),
            "client< HTTP/1.1 101 Switching Protocols".to_owned(),
            ended.to_owned(),
        ]
    };
    assert_eq!(gateway.stop(), [records("/ws/closed"), records("/ws/open")].concat());
}

#[test]
fn a_tunnel_is_asked_for_in_any_case() {
    let (port, _) = upstream(|_, stream| {
        let _ = stream.write_all(SWITCH.as_bytes());
        let mut ping = [0; 4];
        if stream.read_exact(&mut ping).is_ok() {
            let _ = stream.write_all(b"pong");
        }
    });
    let gateway = start("tunnel-case", &format!("routes:\n{}", route("ws", port, "")));
    let mut client = gateway.connect();
    write!(
        client,
        "GET /ws HTTP/1.1\r\nHost: api.example.com\r\nConnection: upgrade\r\nUpgrade: WebSocket\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
    .expect("sent");
    let answer = head(&mut client);
    assert!(answer.starts_with("HTTP/1.1 101 "), "{answer}");
    client.write_all(b"ping").expect("sent");
    let mut pong = [0; 4];
    client.read_exact(&mut pong).expect("echoed");
    assert_eq!(&pong, b"pong");
    drop(client);
    gateway.stop();
}

#[test]
fn stopping_answers_what_it_can_and_records_the_rest() {
    let (reached, waiting) = mpsc::channel();
    let reached = std::sync::Mutex::new(reached);
    let (port, _) = upstream(move |request, stream| {
        let _ = reached.lock().unwrap().send(());
        // Within the grace period, or never
        let slow = !request.starts_with("GET /slow/soon");
        std::thread::sleep(Duration::from_millis(if slow { 5_000 } else { 150 }));
        respond(stream, "200 OK", "hello");
    });
    let gateway = start("stopping", &format!("routes:\n{}", route("slow", port, METADATA)));
    let ask = |path: &str| {
        let mut client = gateway.connect();
        write!(client, "GET {path} HTTP/1.1\r\nHost: api.example.com\r\n\r\n").expect("sent");
        waiting
            .recv_timeout(Duration::from_secs(10))
            .expect("the upstream is asked");
        client
    };
    let (mut soon, mut never) = (ask("/slow/soon"), ask("/slow/never"));
    let address = gateway.address;
    let events = gateway.stop();

    let mut answer = String::new();
    soon.read_to_string(&mut answer).expect("answered and closed");
    assert!(
        answer.starts_with("HTTP/1.1 200 OK\r\n") && answer.ends_with("\r\n\r\nhello"),
        "{answer}"
    );
    let mut none = String::new();
    let _ = never.read_to_string(&mut none);
    assert_eq!(none, "");
    assert!(TcpStream::connect(address).is_err(), "nobody listens any more");
    assert_eq!(
        events,
        [
            "client> GET /slow/soon HTTP/1.1",
            "upstream> GET /slow/soon HTTP/1.1",
            "upstream< HTTP/1.1 200 OK",
            "client< HTTP/1.1 200 OK",
            "end 200 in=0 out=5 asked=true answered=true ended=true [gateway.route.id=slow gateway.target]",
            "client< HTTP/1.1 502 Bad Gateway",
            "client> GET /slow/never HTTP/1.1",
            "upstream> GET /slow/never HTTP/1.1",
            "end 502 in=0 out=0 asked=true answered=false ended=false [gateway.route.id=slow gateway.target]",
        ]
    );
}

fn compressed(dir: &std::path::Path) -> r7_config::server::ServerConfig {
    configured(dir, "shard_size: 4MB\n  compression: zstd")
}

/// Gives the journal so much to write that it holds back whoever asks, as long as its disk is
/// stalled.
/// One past what the journal lets wait: its writer may yet take one, before it finds the disk stalled.
fn fill_backlog(gateway: &Running) {
    let shard = &gateway.journal.shards()[0];
    while shard.backlog() <= BACKLOG {
        gateway
            .journal
            .response_body("filler", &[b'f'; STAGE_SIZE])
            .expect("staged");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_large_body_waits_for_a_slow_journal_piece_by_piece() {
    let length = 40 * STAGE_SIZE;
    let routes = format!(
        "routes:\n  - id: own\n    match:\n      - PathPrefix: {{prefix: /own}}\n    filters:\n      - ReturnResponse: {{status: 200, body: {}}}\n{FULL}",
        "x".repeat(length)
    );
    let gateway = start_with("large-slow", &routes, compressed);
    let shard = &gateway.journal.shards()[0];
    std::thread::scope(|scope| {
        let disk = shard.stall();
        let answer = scope.spawn(|| gateway.get("/own/a"));
        let deadline = Instant::now() + Duration::from_secs(10);
        while shard.backlog() < BACKLOG {
            assert!(Instant::now() < deadline, "the body is journaled as it is sent");
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(50));
        assert!(shard.backlog() <= BACKLOG + 2, "{} stages wait", shard.backlog());
        drop(disk);
        assert_eq!(answer.join().expect("no panic"), (200, "x".repeat(length)));
    });
    let events = gateway.stop();
    let journaled: usize = events
        .iter()
        .filter_map(|e| e.strip_prefix("response body "))
        .map(str::len)
        .sum();
    assert_eq!(journaled, length);
}

#[test]
fn a_request_cut_off_while_the_journal_holds_it_back_is_on_record() {
    let (port, asked) = upstream(|_, stream| respond(stream, "200 OK", "hello"));
    let gateway = start_with(
        "held-back",
        &format!("routes:\n{}", route("metadata", port, METADATA)),
        compressed,
    );
    let journal = gateway.journal.clone();
    let shard = &journal.shards()[0];
    let disk = shard.stall();
    fill_backlog(&gateway);
    let mut client = gateway.connect();
    write!(
        client,
        "GET /metadata/a HTTP/1.1\r\nHost: api.example.com\r\nConnection: close\r\n\r\n"
    )
    .expect("sent");
    client
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("a timeout");
    assert!(client.read(&mut [0]).is_err(), "it is held back");
    gateway.gateway.stop();
    while !gateway.serving.is_finished() {
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(disk);
    let events: Vec<String> = gateway.stop().into_iter().filter(|e| !e.contains("ffff")).collect();
    assert_eq!(
        events,
        [
            "client< HTTP/1.1 502 Bad Gateway",
            "client> GET /metadata/a HTTP/1.1",
            "end 502 in=0 out=0 asked=false answered=false ended=false [gateway.route.id=metadata]",
        ]
    );
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

/// As Java's `JournalStoppedTest`.
#[test]
fn a_stopped_journal_refuses_what_it_cannot_record() {
    let (port, asked) = upstream(|request, stream| match request.split(' ').nth(1).unwrap_or_default() {
        "/fill/a" => respond(stream, "200 OK", &"x".repeat(16 * 1024)),
        path if path.ends_with("/broken") => respond(stream, "502 Bad Gateway", "secret"),
        path if path.starts_with("/switching") => {
            let _ = stream.write_all(SWITCH.as_bytes());
        }
        _ => respond(stream, "200 OK", "ok"),
    });
    let breaker =
        format!("    filters:\n      - CircuitBreaker: {{failure_threshold: 1, cooldown_period: 1h}}\n{ON_5XX}");
    let routes = [
        "unrouted:\n  journal:\n    response: {level: METADATA}\nroutes:\n".to_owned(),
        route("fill", port, FULL),
        route("metadata", port, METADATA),
        route("silent", port, ""),
        route("errors", port, ON_5XX),
        route("guarded", port, &breaker),
        route("switching", port, &ON_5XX.replace("5xx", "\"101\"")),
    ]
    .concat();
    let gateway = start("stopped", &routes);
    // The disk goes away: the shard stops when it needs its next segment. Its warmer may be
    // creating one meanwhile, which leaves the directory not empty for a moment
    while gateway.dir.exists() {
        let _ = std::fs::remove_dir_all(&gateway.dir);
    }
    for _ in 0..100 {
        let _ = gateway
            .connect()
            .write_all(b"GET /fill/a HTTP/1.1\r\nHost: api.example.com\r\n\r\n");
        std::thread::sleep(Duration::from_millis(5));
        if gateway.journal.failure().is_some() {
            break;
        }
    }
    assert!(gateway.journal.failure().is_some(), "the shard stopped");

    let before = asked.load(Ordering::SeqCst);
    let refused = (503, "Service Unavailable: the request cannot be recorded".to_owned());
    assert_eq!(gateway.get("/metadata/a"), refused);
    assert_eq!(gateway.get("/fill/a"), refused);
    assert_eq!(gateway.get("/nowhere"), refused);
    assert_eq!(asked.load(Ordering::SeqCst), before, "no upstream was asked");

    assert_eq!(gateway.get("/silent/a"), (200, "ok".into()));
    assert_eq!(gateway.get("/errors/fine"), (200, "ok".into()));
    let unrecorded = (500, "Internal Server Error: the response cannot be recorded".to_owned());
    assert_eq!(gateway.get("/errors/broken"), unrecorded);

    let mut client = upgrade(&gateway, "/switching/a");
    assert!(head(&mut client).starts_with("HTTP/1.1 500 "));

    // The upstream's failure still counts against it
    let before = asked.load(Ordering::SeqCst);
    for _ in 0..10 {
        assert_eq!(gateway.get("/guarded/broken"), unrecorded);
    }
    assert!(asked.load(Ordering::SeqCst) - before < 5, "the circuit opened");
}

/// On a full disk the shards can only open in the space it makes.
#[test]
fn what_is_due_is_deleted_before_the_shards_open() {
    let dir = std::env::temp_dir().join(format!("r7-gateway-journal-due-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    r7_journal::segment::create_directories(&dir).expect("created");
    let names = || {
        let entries = std::fs::read_dir(&dir).expect("listed");
        let mut names: Vec<_> = entries
            .map(|e| e.expect("read").file_name().into_string().expect("ASCII"))
            .filter(|n| n.starts_with("shard-"))
            .collect();
        names.sort();
        names
    };
    // The counters do not know of segment 8, as when it was restored without them; shard 1 is not opened
    for shard in [0, 1] {
        std::fs::write(dir.join(format!("shard-{shard}.seq")), "7").expect("written");
        for sequence in [6, 7, 8] {
            std::fs::write(dir.join(format!("shard-{shard}-1000-{sequence}-1000-2000.r7f")), "").expect("written");
        }
    }

    let journaling = Journaling::open(&configured(&dir, "retention: {ttl: 7d}"), &env).expect("the journal opens");
    assert_eq!(journaling.retention.swept().deleted, 6);
    let left = names();
    assert!(!left.iter().any(|n| n.ends_with(".r7f")), "{left:?}");
    assert!(
        left.iter().any(|n| n.ends_with("-9.flux")),
        "8 is not given again: {left:?}"
    );
    let counted = std::fs::read_to_string(dir.join("shard-1.seq")).expect("read");
    assert_eq!(counted, "8", "nor by shard 1, should it be opened one day");

    let _ = journaling.journal.close();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two gateways on one directory would seal and delete each other's segments.
#[test]
fn a_directory_another_gateway_journals_to_is_refused() {
    let gateway = start("shared", &format!("routes:\n{}", route("a", 1, METADATA)));
    let refused = Journaling::open(&config(&gateway.dir), &env).err().expect("refused");
    assert!(
        refused.starts_with("another gateway is using the journal in "),
        "{refused}"
    );
    let dir = gateway.dir.clone();
    gateway.stop();
    r7_journal::segment::create_directories(&dir).expect("created");
    assert!(Journaling::open(&config(&dir), &env).is_ok(), "free again");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The Java gateway holds `gateway.lock` with a POSIX lock, which only another process can see.
#[test]
fn a_directory_a_java_gateway_journals_to_is_refused() {
    let dir = std::env::temp_dir().join(format!("r7-gateway-journal-java-{}", std::process::id()));
    r7_journal::segment::create_directories(&dir).expect("created");
    let mut java = std::process::Command::new(std::env::current_exe().expect("this test"))
        .args(["--exact", "a_java_gateway_for_another_test", "--ignored", "--nocapture"])
        .env("R7_TEST_LOCKED_DIRECTORY", &dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("started");
    let mut lines = BufReader::new(java.stdout.take().expect("its output")).lines();
    assert!(
        lines.any(|line| line.is_ok_and(|line| line.ends_with("held"))),
        "it holds the lock"
    );

    let refused = Journaling::open(&config(&dir), &env).err().expect("refused");
    assert!(
        refused.starts_with("another gateway is using the journal in "),
        "{refused}"
    );

    java.kill().expect("killed");
    java.wait().expect("ended");
    assert!(Journaling::open(&config(&dir), &env).is_ok(), "free again");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Locks the file as Java's `FileChannel.tryLock` does, until it is killed.
#[test]
#[ignore = "started by a_directory_a_java_gateway_journals_to_is_refused"]
fn a_java_gateway_for_another_test() {
    let Some(dir) = std::env::var_os("R7_TEST_LOCKED_DIRECTORY") else {
        return;
    };
    let file = std::fs::File::create(PathBuf::from(dir).join("gateway.lock")).expect("the lock file");
    rustix::fs::fcntl_lock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive).expect("locked");
    println!("held");
    let _ = std::io::stdin().read(&mut [0]);
}

/// One piece of a body can be larger than a whole segment.
#[test]
fn a_body_larger_than_a_segment_is_journaled_in_pieces() {
    let body = "0123456789abcdef".repeat(8 * 1024);
    let gateway = start(
        "large",
        &format!(
            "routes:\n  - id: own\n    match:\n      - PathPrefix: {{prefix: /own}}\n    filters:\n      - ReturnResponse: {{status: 200, body: {body}}}\n{FULL}"
        ),
    );
    assert_eq!(gateway.get("/own/a"), (200, body.clone()));
    let events = gateway.stop();
    let journaled: String = events.iter().filter_map(|e| e.strip_prefix("response body ")).collect();
    assert_eq!(journaled, body);
    assert!(events.last().is_some_and(|e| e.starts_with("end 200 in=0 out=131072 ")));
}

/// A gateway whose route `guarded` has a client's request waiting in `JwtAuth`, for keys that take
/// their time. `rest` is the route's configuration after that filter.
fn waiting_for_keys(name: &str, rest: &str) -> (Running, TcpStream) {
    use base64::Engine;
    let (reached, waiting) = mpsc::channel();
    let reached = std::sync::Mutex::new(reached);
    let (port, _) = upstream(move |_, _| {
        let _ = reached.lock().unwrap().send(());
        std::thread::sleep(Duration::from_secs(5));
    });
    let filter = format!(
        "    filters:\n      - JwtAuth: {{issuer: https://auth.example.com, jwks_url: 'http://127.0.0.1:{port}/keys', audience: a}}\n{rest}"
    );
    let gateway = start(name, &format!("routes:\n{}", route("guarded", port, &filter)));
    let part = |json: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json);
    let token = [
        part(r#"{"alg":"RS256","kid":"a"}"#),
        part(r#"{"iss":"https://auth.example.com","aud":"a","sub":"s","exp":99999999999}"#),
        part("signature"),
    ]
    .join(".");
    let mut client = gateway.connect();
    write!(
        client,
        "GET /guarded/a HTTP/1.1\r\nHost: api.example.com\r\nAuthorization: Bearer {token}\r\n\r\n"
    )
    .expect("sent");
    waiting
        .recv_timeout(Duration::from_secs(10))
        .expect("the keys are fetched");
    (gateway, client)
}

/// Cut off while a request filter waits, an exchange still has its route's response rules applied.
#[test]
fn an_exchange_cut_off_in_a_filter_is_recorded_by_the_response_rules() {
    let (gateway, _client) = waiting_for_keys("filter", ON_5XX);
    let events = gateway.stop();
    assert!(
        events.last().is_some_and(|e| e.starts_with("end 502 ")),
        "recorded: {events:?}"
    );
}

/// Cut off before `SimpleMetrics` ran, and journaled nowhere, it is counted by that filter still.
#[test]
fn an_exchange_cut_off_before_the_metrics_filter_is_counted() {
    let (gateway, _client) = waiting_for_keys("filter-metrics", "      - SimpleMetrics: {}\n");
    let metrics = gateway.gateway.current().shared.metrics.clone();
    assert!(gateway.stop().is_empty());
    let [(_, bucket)] = metrics.all().try_into().ok().expect("one route");
    let view = bucket.view("guarded");
    assert_eq!(view.request_statistics.client_statuses, [(502, 1)].into());
    assert_eq!(view.request_statistics.active, 0);
}

fn runtime(routes: &str) -> Result<r7_server::runtime::Runtime, String> {
    let snapshot = r7_core::build::build_from("routes.yaml".as_ref(), routes, &env).expect("routes.yaml");
    let server = config(&std::env::temp_dir().join("r7-gateway-journal-unopened"));
    r7_server::runtime::Runtime::new(&server, &snapshot, Shared::default())
}

/// A route whose rules can only cap a body or say NONE again journals nothing, and needs no
/// journal.
#[test]
fn rules_that_raise_no_level_leave_a_route_silent() {
    let routes = |level: &str| {
        format!(
            "routes:\n{}",
            route(
                "a",
                1,
                &format!(
                    "    journal:\n      on_request:\n        - match: [Method: {{include: [GET]}}]\n          request: {{level: {level}, truncate_body_at: 1KB}}\n"
                )
            )
        )
    };
    let silent = runtime(&routes("NONE")).expect("needs no journal");
    assert!(silent.routes.list[0].journal.is_none());
    assert!(
        runtime(&routes("METADATA"))
            .err()
            .expect("refused")
            .contains("is journaled")
    );
}

/// Routes that inherit a rule share it, and with it the count of its failures.
#[test]
fn an_inherited_rule_is_compiled_once() {
    let gateway = start(
        "inherited",
        &format!(
            "journal:\n  on_request:\n    - match: [Method: {{include: [GET]}}]\n      request: {{level: METADATA}}\nroutes:\n{}{}",
            route("a", 1, ""),
            route("b", 1, "")
        ),
    );
    let rule = |route: usize| {
        let policy = gateway.gateway.current().routes.list[route].journal.clone();
        policy.expect("journaled").on_request[0].clone()
    };
    assert!(Arc::ptr_eq(&rule(0), &rule(1)));
    gateway.stop();
}
