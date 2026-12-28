//! The filter and the predicate in a running gateway, as a client sees them.

use example_plugin::{BlockToken, HasHeader};
use r7::http;
use r7::testing::{RunningGateway, TestGateway};

/// A route for requests with an X-Key, which BlockToken guards, in front of the test upstream.
fn start(blocked: &str) -> Result<RunningGateway, String> {
    let routes = format!(
        "routes:
  - id: with-key
    match:
      - HasHeader:
          header_name: X-Key
    filters:
      - BlockToken:
          token_header: X-Key
          blocked_token: '{blocked}'
    journal:
      request:
        level: METADATA
      response:
        level: METADATA
    upstream:
      targets:
        - url: {}
",
        TestGateway::upstream()
    );
    TestGateway::new()
        .filter::<BlockToken>()
        .predicate::<HasHeader>()
        .start(&routes)
}

fn with_key(key: &str) -> http::Request<Vec<u8>> {
    http::Request::get("/orders")
        .header("Host", "app.example.com")
        .header("X-Key", key)
        .body(Vec::new())
        .expect("a request")
}

#[test]
fn the_blocked_token_is_refused_and_others_go_upstream() {
    let gateway = start("stolen").expect("routes.yaml");

    let refused = gateway.request(with_key("stolen"));
    assert_eq!(refused.status(), 403);
    assert_eq!(refused.body(), b"Access Denied");

    let passed = gateway.request(with_key("mine"));
    assert_eq!(passed.status(), 200);
    // The test upstream answers with the request head it got
    let upstream_saw = String::from_utf8_lossy(passed.body()).to_lowercase();
    assert!(upstream_saw.starts_with("get /orders http/1.1"), "{upstream_saw}");
    assert!(upstream_saw.contains("x-key: mine"), "{upstream_saw}");
}

#[test]
fn a_request_without_the_header_matches_no_route() {
    let gateway = start("stolen").expect("routes.yaml");
    assert_eq!(gateway.get("/orders").status(), 404);
}

#[test]
fn an_empty_token_is_refused_at_its_line() {
    let refused = start("").err().expect("refused");
    assert!(
        refused.contains("routes.yaml:7:") && refused.contains("blocked_token must not be empty"),
        "{refused}"
    );
}

#[test]
fn every_exchange_is_on_record() {
    let gateway = start("stolen").expect("routes.yaml");
    gateway.request(with_key("stolen"));
    gateway.request(with_key("mine"));
    let journal = gateway.journal();
    assert_eq!(journal.len(), 2, "{journal:?}");
    assert!(journal[0].contains("\"status\":403"), "{}", journal[0]);
}
