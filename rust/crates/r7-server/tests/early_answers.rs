//! A request answered before its body has arrived is the last on its connection: the answer says
//! so, and nothing sent after it is read as another request.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

use r7_server::reload::Gateway;
use r7_server::runtime::{Runtime, Shared};

const ROUTES: &str = "routes:
  - id: moved
    match:
      - PathPrefix:
          prefix: /moved
    filters:
      - TemplateRedirect:
          target: /elsewhere
  - id: relayed
    match:
      - PathPrefix:
          prefix: /
    upstream:
      targets:
        - url: http://127.0.0.1:UPSTREAM
";

/// Reads a head and `Content-Length` bytes of body, the length unread when `head_only`.
fn message(stream: &mut TcpStream, head_only: bool) -> Option<String> {
    let mut read = Vec::new();
    let mut byte = [0];
    while !read.ends_with(b"\r\n\r\n") {
        if !matches!(stream.read(&mut byte), Ok(1)) {
            return None;
        }
        read.push(byte[0]);
    }
    let head = String::from_utf8(read).ok()?.to_ascii_lowercase();
    if !head_only {
        let length = head
            .split("content-length: ")
            .nth(1)
            .and_then(|rest| rest.split("\r\n").next())
            .map_or(0, |length| length.parse().expect("a length"));
        stream.read_exact(&mut vec![0; length]).ok()?;
    }
    Some(head)
}

/// Answers `/early` once it has the head, and anything else once it has the body too.
fn upstream() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bound");
    let port = listener.local_addr().expect("bound").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.expect("accepted");
            std::thread::spawn(move || {
                let mut start = [0; 11];
                while stream.read_exact(&mut start).is_ok() {
                    let early = start.starts_with(b"POST /early");
                    if message(&mut stream, early).is_none() {
                        return;
                    }
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
                    if early {
                        // Open, and waiting for the body
                        let _ = stream.read_to_end(&mut Vec::new());
                        return;
                    }
                }
            });
        }
    });
    port
}

fn with_gateway(test: impl FnOnce(SocketAddr)) {
    let routes = ROUTES.replace("UPSTREAM", &upstream().to_string());
    let env = |name: &str| (name == "R7_FINGERPRINT_KEY").then(|| "only-for-this-test-and-long-enough".to_owned());
    let config = r7_config::server::load("server.yaml".as_ref(), Some(""), &env).expect("server.yaml");
    let snapshot = r7_core::build::build_from("routes.yaml".as_ref(), &routes, &env).expect("routes.yaml");
    let gateway = Gateway::new(Runtime::new(&config, &snapshot, Shared::default()).expect("the routes start"));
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
    test(address);
    gateway.stop();
    serving.join().expect("no panic");
}

fn connect(address: SocketAddr) -> TcpStream {
    let client = TcpStream::connect(address).expect("connected");
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("a timeout");
    client
}

#[test]
fn an_answer_before_the_body_closes_the_connection() {
    for (path, status) in [("/early", "200"), ("/moved", "302")] {
        for framing in ["Content-Length: 30", "Transfer-Encoding: chunked"] {
            // One each: the upstream is still waiting on the connection it had
            with_gateway(|address| {
                let mut client = connect(address);
                let head = format!("POST {path} HTTP/1.1\r\nHost: api.example.com\r\n{framing}\r\n\r\n");
                client.write_all(head.as_bytes()).expect("sent");
                let answer = message(&mut client, false).unwrap_or_else(|| panic!("{path} {framing}: no answer"));
                assert!(answer.starts_with(&format!("http/1.1 {status} ")), "{answer}");
                assert!(answer.contains("\r\nconnection: close\r\n"), "{answer}");
                // Longer than the body that is owed: what is left over is not a request either
                let next =
                    b"GET /next HTTP/1.1\r\nHost: api.example.com\r\nCookie: a=b\r\n\r\nGET /next HTTP/1.1\r\n\r\n";
                let _ = client.write_all(next);
                let mut rest = Vec::new();
                // Its end or a reset, never the read timeout: the connection is closed
                if let Err(e) = client.read_to_end(&mut rest) {
                    let closed = matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted);
                    assert!(closed, "{path} {framing}: {e}");
                }
                assert_eq!(String::from_utf8_lossy(&rest), "", "{path} {framing}");
            });
        }
    }
}

#[test]
fn an_answer_after_the_body_keeps_the_connection() {
    with_gateway(|address| {
        let mut client = connect(address);
        for body in ["Content-Length: 5\r\n\r\nhello", "Content-Length: 0\r\n\r\n", "\r\n"] {
            let request = format!("POST /read HTTP/1.1\r\nHost: api.example.com\r\n{body}");
            client.write_all(request.as_bytes()).expect("sent");
            let answer = message(&mut client, false).expect("answered");
            assert!(answer.starts_with("http/1.1 200 "), "{answer}");
            assert!(!answer.contains("connection: close"), "{answer}");
        }
    });
}
