//! An upstream whose body goes unseen behind a 205 is still read to its end, with nothing else
//! watching the exchange, so that its connection serves the next request.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use r7_server::reload::Gateway;
use r7_server::runtime::{Runtime, Shared};

fn until_blank_line(stream: &mut TcpStream) -> Option<String> {
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") {
        if !matches!(stream.read(&mut byte), Ok(1)) {
            return None;
        }
        head.push(byte[0]);
    }
    String::from_utf8(head).ok()
}

/// Answers 200 with a body to every request, and counts its connections.
fn upstream(connections: Arc<AtomicUsize>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bound");
    let port = listener.local_addr().expect("bound").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.expect("accepted");
            connections.fetch_add(1, Ordering::SeqCst);
            std::thread::spawn(move || {
                while until_blank_line(&mut stream).is_some() {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nunseen");
                }
            });
        }
    });
    port
}

#[test]
fn the_upstream_s_connection_is_used_again() {
    let connections = Arc::new(AtomicUsize::new(0));
    let routes = format!(
        "routes:
  - id: reset
    match:
      - PathPrefix:
          prefix: /
    filters:
      - SetStatus:
          status: 205
    journal:
      request:
        level: NONE
      response:
        level: NONE
    upstream:
      targets:
        - url: http://127.0.0.1:{}
",
        upstream(connections.clone())
    );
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

    let mut client = TcpStream::connect(address).expect("connected");
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("a timeout");
    let requests = 5;
    for _ in 0..requests {
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: api.example.com\r\n\r\n")
            .expect("sent");
        let head = until_blank_line(&mut client).expect("answered");
        assert!(head.starts_with("HTTP/1.1 205 "), "{head}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let used = connections.load(Ordering::SeqCst);
    assert!(used < requests, "{used} connections for {requests} requests");
    drop(client);
    gateway.stop();
    serving.join().expect("no panic");
}
