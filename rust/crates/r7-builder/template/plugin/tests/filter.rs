//! The filter in a running gateway, as a client sees it.

use r7::testing::TestGateway;
use {{crate}}::{{filter}};

fn routes(header_name: &str) -> String {
    format!(
        "routes:
  - id: hello
    match:
      - PathPrefix:
          prefix: /
    filters:
      - {{filter}}:
          header_name: '{header_name}'
      - ReturnResponse:
          status: 200
          body: hello
"
    )
}

#[test]
fn a_request_passes() {
    let gateway = TestGateway::new()
        .filter::<{{filter}}>()
        .start(&routes("X-Example"))
        .expect("routes.yaml");
    let answer = gateway.get("/");
    assert_eq!(answer.status(), 200);
    assert_eq!(answer.body(), b"hello");
}

#[test]
fn an_empty_header_name_is_refused_at_its_line() {
    let refused = TestGateway::new()
        .filter::<{{filter}}>()
        .start(&routes(""))
        .err()
        .expect("refused");
    assert!(refused.contains("routes.yaml:7:"), "{refused}");
    assert!(refused.contains("header_name must not be empty"), "{refused}");
}
