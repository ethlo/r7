//! Filters and predicates that are not r7's own, in a running gateway: what each stage hands them
//! and does with what they do, and what becomes of a request one of them panics on.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use r7_core::extensions::Extensions;
use r7_server::extension::{
    self, Answer, ClientRequest, ClientResponse, Completed, DeclarationLevel, Filter, Predicate, Request, Response,
    ResponsePredicate, UpstreamRequest,
};
use r7_server::recording::Journaling;
use r7_server::reload::Gateway;
use r7_server::runtime::{Runtime, Shared};
use serde::Deserialize;

/// What every exchange was once it was over.
static TOLD: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Has a part in every stage, and panics in the one the client names.
struct Tenant {
    key_header: String,
}

#[derive(Deserialize)]
struct TenantConfig {
    key_header: String,
    max_body: Option<u64>,
}

/// Handed from one stage to the next.
#[derive(Clone, Debug, PartialEq)]
struct Found(String);

fn panics_in(request: &Request<'_>, stage: &str) {
    assert!(request.header("X-Panic") != Some(stage), "asked to, in {stage}");
}

/// Holds the worker longer than a plug-in may, in the stage the client names.
fn blocks_in(request: &Request<'_>, stage: &str) {
    if request.header("X-Block") == Some(stage) {
        hold_the_thread();
    }
}

fn hold_the_thread() {
    std::thread::sleep(r7_server::held::SLOW + Duration::from_millis(5));
}

impl Filter for Tenant {
    const NAME: &'static str = "Tenant";
    type Config = TenantConfig;

    fn new(config: TenantConfig) -> Result<Self, String> {
        if config.max_body == Some(0) {
            return Err("max_body must be above 0".to_owned());
        }
        Ok(Self {
            key_header: config.key_header,
        })
    }

    async fn on_client_request(&self, exchange: &mut ClientRequest<'_>) -> Result<(), Answer> {
        panics_in(&exchange.request(), "client request");
        blocks_in(&exchange.request(), "client request");
        let key = exchange.request().header(&self.key_header).map(str::to_owned);
        // As a lookup in another service would
        tokio::time::sleep(Duration::from_millis(1)).await;
        let tenant = key
            .as_deref()
            .and_then(|key| key.strip_prefix("key-of-"))
            .ok_or_else(|| {
                Answer::text(401, "Who are you?")
                    .header("Set-Cookie", "a=1")
                    .header("Set-Cookie", "b=2")
            })?;
        exchange.set_identity("api_key", tenant, None);
        exchange.set_attribute("tenant", tenant);
        if exchange.request().path() == "/attribute" {
            exchange.set_attribute("place", "caf\u{e9}");
        }
        exchange.limit_request_body(5);
        let path = exchange.request().path().to_owned();
        match path.as_str() {
            "/both" => return Err(Answer::new(204)),
            "/scheme" => exchange.set_identity("\u{4e00}", tenant, None),
            _ => {}
        }
        exchange.attachments().insert(Found(tenant.to_owned()));
        Ok(())
    }

    async fn on_upstream_request(&self, exchange: &mut UpstreamRequest<'_>) -> Result<(), Answer> {
        panics_in(&exchange.request(), "upstream request");
        let Some(Found(tenant)) = exchange.attachments().get::<Found>().cloned() else {
            return Err(Answer::new(500));
        };
        match exchange.query("mode") {
            Some("away") => return Err(Answer::new(204).header("X-Tenant", tenant)),
            Some("length") => exchange.set_header("content-length", "3"),
            Some("remove") => exchange.remove_header("Transfer-Encoding"),
            Some("cookies") => exchange.set_cookie("a", "1; b=2"),
            Some("wide") => exchange.set_attribute("a", "\u{4e00}"),
            Some("relative") => {
                exchange.set_path("items");
                return Ok(());
            }
            _ => {}
        }
        let path = format!("/{tenant}{}", exchange.request().path());
        exchange.set_path(&path);
        let key_header = self.key_header.clone();
        exchange.remove_header(&key_header);
        // The client's own, X_Tenant too, which a backend may read as X-Tenant
        exchange.remove_header_in_every_spelling("x-tenant");
        exchange.set_header("X-Tenant", &tenant);
        exchange.set_query("tenant", &tenant);
        exchange.remove_query("debug");
        exchange.set_cookie("tenant", &tenant);
        Ok(())
    }

    fn on_client_response(&self, exchange: &mut ClientResponse<'_>) {
        panics_in(&exchange.request(), "client response");
        let asked = exchange.upstream_status().map_or("no".to_owned(), |s| s.to_string());
        exchange.set_header("X-Upstream", &asked);
        if exchange.request().query("upstream") == Some("block") {
            exchange.set_header("X-Block", "journal rule");
        }
        exchange.remove_header("X-Secret");
        if exchange.status() == 202 {
            let reset = exchange.request().path() == "/reset";
            exchange.set_status(if reset { 205 } else { 200 });
        }
        if let Some(value) = exchange.request().header("X-Reflect").map(str::to_owned) {
            // What was sent as two bytes and cannot be a header's text
            exchange.set_header("X-Reflected", &format!("{value}\r\nX-Injected: 1"));
        }
    }

    fn on_completed(&self, exchange: &Completed<'_>) {
        let found = exchange
            .attachments()
            .get::<Found>()
            .map(|Found(tenant)| tenant.as_str());
        let told = format!(
            "{} {} {} {:?} {:?} {:?} {}",
            exchange.route(),
            exchange.request().path(),
            exchange.response().status(),
            found,
            exchange.upstream_outcome(),
            exchange.upstream_status(),
            if exchange.delivered() { "delivered" } else { "cut off" },
        );
        assert!(exchange.duration() > Duration::ZERO && !exchange.request_id().is_empty());
        TOLD.lock().expect("no panic holds it").push(told);
        panics_in(&exchange.request(), "completed");
    }
}

/// No settings, and only where its state is one route's.
struct PerRoute;

#[derive(Deserialize)]
struct Nothing {}

impl Filter for PerRoute {
    const NAME: &'static str = "PerRoute";
    const LEVELS: &'static [DeclarationLevel] = &[DeclarationLevel::Route];
    type Config = Nothing;

    fn new(_: Nothing) -> Result<Self, String> {
        Ok(Self)
    }

    /// Blocks before it has a future to return, when asked to.
    fn on_upstream_request(
        &self,
        exchange: &mut UpstreamRequest<'_>,
    ) -> impl std::future::Future<Output = Result<(), Answer>> + Send {
        blocks_in(&exchange.request(), "before its future");
        std::future::ready(Ok(()))
    }
}

struct HasHeader(String);

#[derive(Deserialize)]
struct HasHeaderConfig {
    header_name: String,
}

impl Predicate for HasHeader {
    const NAME: &'static str = "HasHeader";
    type Config = HasHeaderConfig;

    fn new(config: HasHeaderConfig) -> Result<Self, String> {
        Ok(Self(config.header_name))
    }

    fn test(&self, request: &Request<'_>) -> bool {
        panics_in(request, "predicate");
        blocks_in(request, "predicate");
        request.header(&self.0).is_some()
    }
}

struct Teapot;

impl ResponsePredicate for Teapot {
    const NAME: &'static str = "Teapot";
    type Config = Nothing;

    fn new(_: Nothing) -> Result<Self, String> {
        Ok(Self)
    }

    fn test(&self, response: &Response<'_>) -> bool {
        assert!(
            response.header("X-Upstream") != Some("no"),
            "asked to, in a journal rule"
        );
        if response.header("X-Block") == Some("journal rule") {
            hold_the_thread();
        }
        response.status() == 418
    }
}

fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let mut extensions = Extensions::default();
        extension::filter::<Tenant>(&mut extensions);
        extension::filter::<PerRoute>(&mut extensions);
        extension::predicate::<HasHeader>(&mut extensions);
        extension::response_predicate::<Teapot>(&mut extensions);
        extensions.install().expect("no name twice");
    });
}

fn env(name: &str) -> Option<String> {
    (name == "R7_FINGERPRINT_KEY").then(|| "only-for-this-test-and-long-enough".to_owned())
}

/// Answers 202 with the request head it got as the body, and 418 for `/tenant/tea`.
fn upstream() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bound");
    let port = listener.local_addr().expect("bound").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.expect("accepted");
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0];
                while matches!(stream.read(&mut byte), Ok(1)) {
                    head.push(byte[0]);
                    if head.ends_with(b"\r\n\r\n") {
                        let status = if head.windows(4).any(|w| w == b"/tea") {
                            418
                        } else {
                            202
                        };
                        let answer = format!(
                            "HTTP/1.1 {status} It\r\nX-Secret: 1\r\nContent-Length: {}\r\n\r\n",
                            head.len()
                        );
                        let _ = stream.write_all(answer.as_bytes());
                        let _ = stream.write_all(&head);
                        head.clear();
                    }
                }
            });
        }
    });
    port
}

struct Running {
    address: SocketAddr,
    gateway: Arc<Gateway>,
    journaling: Arc<Journaling>,
    dir: PathBuf,
    serving: std::thread::JoinHandle<()>,
}

fn start(name: &str) -> Running {
    install();
    let dir = std::env::temp_dir().join(format!("r7-extensions-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let server = format!(
        "storage:\n  work_dir: {}\n  shard_count: 1\n  pre_fault: false\n  shard_size: 64KB\n  compression: none\n",
        dir.display()
    );
    let config = r7_config::server::load("server.yaml".as_ref(), Some(&server), &env).expect("server.yaml");
    let routes = format!(
        "unrouted:
  journal:
    request:
      level: METADATA
    response:
      level: METADATA
routes:
  - id: {name}
    match:
      - HasHeader:
          header_name: X-Key
    filters:
      - Tenant:
          key_header: X-Key
      - PerRoute:
    journal:
      on_response:
        - match:
            - Teapot:
          response:
            level: METADATA
        - match:
            - Status:
                include: [500]
          response:
            level: METADATA
      request:
        level: METADATA
    upstream:
      targets:
        - url: http://127.0.0.1:{}
",
        upstream()
    );
    let snapshot = r7_core::build::build_from("routes.yaml".as_ref(), &routes, &env).expect("routes.yaml");
    let journaling = Journaling::open(&config, &env).expect("the journal opens");
    let shared = Shared {
        journaling: Some(journaling.clone()),
        ..Shared::default()
    };
    let gateway = Gateway::new(Runtime::new(&config, &snapshot, shared).expect("the routes start"));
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
        journaling,
        dir,
        serving,
    }
}

impl Running {
    /// One request on a connection of its own, its answer in lower case.
    fn send(&self, target: &str, headers: &str) -> String {
        self.send_with(target, headers, "")
    }

    fn send_with(&self, target: &str, headers: &str, body: &str) -> String {
        let mut stream = TcpStream::connect(self.address).expect("connected");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("a timeout");
        let request =
            format!("GET {target} HTTP/1.1\r\nHost: api.example.com\r\nConnection: close\r\n{headers}\r\n{body}");
        stream.write_all(request.as_bytes()).expect("sent");
        let mut answer = String::new();
        stream.read_to_string(&mut answer).expect("answered");
        answer.to_lowercase()
    }

    /// What the completed stage was told of the exchange with `path`.
    fn told(&self, path: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let told = TOLD.lock().expect("no panic holds it");
            if let Some(it) = told.iter().find(|t| t.contains(&format!(" {path} "))) {
                return it.clone();
            }
            drop(told);
            assert!(Instant::now() < deadline, "not told of {path}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Stops the gateway, for the text of its journal.
    fn stop(self) -> String {
        self.gateway.stop();
        self.serving.join().expect("no panic");
        self.journaling.journal.close().expect("closed");
        let mut text = String::new();
        for segment in r7_journal::sealed_segments(&self.dir).expect("listed") {
            let bytes = std::fs::read(segment).expect("read");
            text.extend(bytes.iter().map(|&b| char::from(b)));
        }
        let _ = std::fs::remove_dir_all(&self.dir);
        text
    }
}

#[test]
fn a_filter_has_a_part_in_every_stage() {
    let gateway = start("stages");
    let answer = gateway.send(
        "/orders?debug=1&x=2",
        "X-Key: key-of-acme\r\nX_Tenant: forged\r\nx-TENANT: forged\r\n",
    );
    assert!(answer.starts_with("http/1.1 200 "), "{answer}");
    assert!(answer.contains("\r\nx-upstream: 202\r\n"), "{answer}");
    assert!(!answer.contains("x-secret"), "{answer}");
    let (_, sent) = answer.split_once("\r\n\r\n").expect("a head");
    assert!(sent.starts_with("get /acme/orders?x=2&tenant=acme http/1.1"), "{sent}");
    assert!(sent.contains("x-tenant: acme\r\n"), "{sent}");
    assert!(!sent.contains("forged"), "{sent}");
    assert!(sent.contains("cookie: tenant=acme\r\n"), "{sent}");
    assert!(!sent.contains("x-key"), "{sent}");
    assert_eq!(
        gateway.told("/orders"),
        "stages /orders 200 Some(\"acme\") Answered Some(202) delivered"
    );
    assert!(gateway.send("/", "").starts_with("http/1.1 404 "), "the predicate");
    let refused = gateway.send_with("/large", "X-Key: key-of-acme\r\nContent-Length: 6\r\n", "123456");
    assert!(refused.starts_with("http/1.1 413 "), "{refused}");

    let journal = gateway.stop();
    assert!(journal.contains("tenant") && journal.contains("api_key"));
}

/// Not one byte of a longer body is asked for, or a filter that answers would let it by.
#[test]
fn a_body_said_to_be_too_long_is_refused_at_once() {
    let gateway = start("length");
    let refused = gateway.send("/said?mode=away", "X-Key: key-of-acme\r\nContent-Length: 6\r\n");
    assert!(refused.starts_with("http/1.1 413 "), "{refused}");
    let refused = gateway.send("/both", "X-Key: key-of-acme\r\nContent-Length: 6\r\n");
    assert!(
        refused.starts_with("http/1.1 413 "),
        "by the filter that answers: {refused}"
    );
    gateway.stop();
}

/// A 205 has no content (RFC 9110 §15.3.6), and the upstream's is read all the same.
#[test]
fn a_filter_can_leave_the_client_without_a_body() {
    let gateway = start("reset");
    let answer = gateway.send("/reset", "X-Key: key-of-acme\r\n");
    assert!(answer.starts_with("http/1.1 205 "), "{answer}");
    assert!(
        answer.contains("content-length: 0\r\n") && answer.ends_with("\r\n\r\n"),
        "{answer}"
    );
    assert_eq!(
        gateway.told("/reset"),
        "reset /reset 205 Some(\"acme\") Answered Some(202) delivered"
    );
    gateway.stop();
}

#[test]
fn what_would_break_the_message_or_the_journal_is_a_500() {
    let gateway = start("refused");
    for mode in ["length", "remove", "cookies", "wide", "relative"] {
        let answer = gateway.send(&format!("/{mode}?mode={mode}"), "X-Key: key-of-acme\r\n");
        assert!(answer.starts_with("http/1.1 500 "), "{mode}: {answer}");
    }
    let answer = gateway.send("/scheme", "X-Key: key-of-acme\r\n");
    assert!(answer.starts_with("http/1.1 500 "), "{answer}");
    let answer = gateway.send("/attribute", "X-Key: key-of-acme\r\n");
    assert!(answer.starts_with("http/1.1 200 "), "{answer}");
    assert!(gateway.stop().contains("caf\u{e9}"));
}

/// Neither its settings, which can be secrets, nor fewer stages than it runs in.
#[test]
fn the_management_port_shows_its_summary_and_stages() {
    install();
    let routes = "routes:\n  - id: a\n    match: []\n    filters:\n      - Tenant: {key_header: X-Hidden}\n    upstream:\n      targets: [{url: 'http://127.0.0.1:1'}]\n";
    let snapshot = r7_core::build::build_from("routes.yaml".as_ref(), routes, &env).expect("routes.yaml");
    let none = r7_config::safe_headers::HeaderNameSet::resolve(&[], [], []);
    let safe = r7_core::view::SafeHeaders {
        request: &none,
        response: &none,
    };
    let view = r7_core::view::route_config(&snapshot.routes[0], 0, &safe);
    assert_eq!(view["filters"][0]["args"]["key_header"], "******");
    let node = &view["filter_nodes"];
    for stage in [
        "on_client_request",
        "on_upstream_request",
        "on_client_response",
        "on_completed",
    ] {
        assert_eq!(node[stage], true, "{stage}");
    }
}

#[test]
fn a_filter_answers_in_either_request_stage() {
    let gateway = start("answers");
    let answer = gateway.send("/who", "X-Key: none\r\n");
    assert!(answer.starts_with("http/1.1 401 "), "{answer}");
    assert!(answer.contains("set-cookie: a=1\r\nset-cookie: b=2\r\n"), "{answer}");
    assert!(
        answer.contains("content-type: text/plain; charset=utf-8\r\n"),
        "{answer}"
    );
    assert!(answer.contains("x-content-type-options: nosniff\r\n"), "{answer}");
    assert!(answer.contains("x-upstream: no\r\n"), "{answer}");
    assert!(answer.ends_with("\r\n\r\nwho are you?"), "{answer}");
    assert_eq!(gateway.told("/who"), "answers /who 401 None NotAsked None delivered");

    let answer = gateway.send("/later?mode=away", "X-Key: key-of-acme\r\n");
    assert!(answer.starts_with("http/1.1 204 "), "{answer}");
    assert!(answer.contains("x-tenant: acme\r\n"), "{answer}");
    gateway.stop();
}

#[test]
fn a_panic_is_a_500_that_is_on_record() {
    let gateway = start("panics");
    for (at, stage) in ["client request", "upstream request", "client response"]
        .into_iter()
        .enumerate()
    {
        let path = format!("/panic{at}");
        let answer = gateway.send(&path, &format!("X-Key: key-of-acme\r\nX-Panic: {stage}\r\n"));
        assert!(answer.starts_with("http/1.1 500 "), "{stage}: {answer}");
        assert!(
            !answer.contains("asked to") && !answer.contains("x-secret"),
            "{stage}: {answer}"
        );
        assert!(gateway.told(&path).contains(" 500 "), "{stage}");
    }
    let answer = gateway.send("/nowhere", "X-Key: key-of-acme\r\nX-Panic: predicate\r\n");
    assert!(answer.starts_with("http/1.1 500 "), "{answer}");
    let answer = gateway.send("/after", "X-Key: key-of-acme\r\nX-Panic: completed\r\n");
    assert!(
        answer.starts_with("http/1.1 200 "),
        "nobody is left to answer: {answer}"
    );
    // A value that would add a header of its own
    let answer = gateway.send("/split", "X-Key: key-of-acme\r\nX-Reflect: a\r\n");
    assert!(answer.starts_with("http/1.1 500 "), "{answer}");
    assert!(!answer.contains("x-injected"), "{answer}");
    let answer = gateway.send("/still", "X-Key: key-of-acme\r\n");
    assert!(answer.starts_with("http/1.1 200 "), "it goes on: {answer}");

    let journal = gateway.stop();
    assert_eq!(
        journal.matches("HTTP/1.1 500").count(),
        5,
        "the predicate, three stages and the split header"
    );
    assert!(
        journal.contains("gateway.unrouted.reason") && journal.contains("failed"),
        "the predicate"
    );
}

#[test]
fn a_response_predicate_decides_what_is_recorded() {
    let gateway = start("teapot");
    gateway.send("/tea", "X-Key: key-of-acme\r\n");
    gateway.send("/coffee", "X-Key: key-of-acme\r\n");
    let journal = gateway.stop();
    assert!(journal.contains("HTTP/1.1 418") && !journal.contains("HTTP/1.1 200"));
}

#[test]
fn a_configuration_it_refuses_names_the_place() {
    install();
    let problems = |filters: &str| {
        let routes = format!(
            "routes:\n  - id: a\n    match: []\n    filters:\n{filters}    upstream:\n      targets: [{{url: 'http://127.0.0.1:1'}}]\n"
        );
        match r7_core::build::build_from("routes.yaml".as_ref(), &routes, &env) {
            Ok(_) => String::new(),
            Err(e) => e.to_string(),
        }
    };
    assert_eq!(problems("      - PerRoute:\n      - PerRoute: {}\n"), "");
    for (filters, problem) in [
        (
            "      - Tenant: {key_header: a, max_body: 0}\n",
            "filters[0].Tenant: max_body must be above 0",
        ),
        ("      - Tenant: {}\n", "key_header"),
        ("      - Tenant: {key_header: a, other: 1}\n", "other"),
        ("      - Tennant: {key_header: a}\n", "Did you mean 'Tenant'?"),
    ] {
        let refused = problems(filters);
        assert!(
            refused.contains("routes.yaml:5") && refused.contains(problem),
            "{refused}"
        );
    }
    let root = "filters:\n  - PerRoute:\nroutes:\n  - id: a\n    match: []\n    upstream:\n      targets: [{url: 'http://127.0.0.1:1'}]\n";
    let refused = r7_core::build::build_from("routes.yaml".as_ref(), root, &env)
        .expect_err("refused")
        .to_string();
    assert!(refused.contains("can be declared on a route only"), "{refused}");
    let early = "routes:\n  - id: a\n    match:\n      - Teapot:\n    upstream:\n      targets: [{url: 'http://127.0.0.1:1'}]\n";
    let refused = r7_core::build::build_from("routes.yaml".as_ref(), early, &env)
        .expect_err("refused")
        .to_string();
    assert!(refused.contains("use it in on_response"), "{refused}");
}

/// Each is named by what it is called in routes.yaml and the method that held the worker.
#[test]
fn a_call_that_holds_the_worker_is_counted_by_name_and_stage() {
    let gateway = start("blocks");
    let count = |name: &str, stage: &str| {
        r7_server::held::counts()
            .iter()
            .find(|(call, _)| call.name == name && call.stage == stage)
            .map_or(0, |(_, count)| *count)
    };
    let before = (
        count("Tenant", "on_client_request"),
        count("HasHeader", "test"),
        count("Teapot", "test"),
        count("PerRoute", "on_upstream_request"),
    );
    for stage in ["client request", "predicate", "before its future"] {
        // A path of its own: other tests look for what they sent by theirs
        let answer = gateway.send("/held", &format!("X-Key: key-of-acme\r\nX-Block: {stage}\r\n"));
        assert!(answer.starts_with("http/1.1 200 "), "{stage}: {answer}");
    }
    let answer = gateway.send("/tea?upstream=block", "X-Key: key-of-acme\r\n");
    assert!(answer.starts_with("http/1.1 418 "), "{answer}");
    assert!(count("Tenant", "on_client_request") > before.0);
    assert!(count("HasHeader", "test") > before.1);
    assert!(count("PerRoute", "on_upstream_request") > before.3);
    gateway.stop();
    assert!(count("Teapot", "test") > before.2);
}
