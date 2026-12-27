//! Active health checks against live targets.

use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use r7_server::health::{self, HealthSpec};
use r7_server::upstream::{Options, Upstream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// A target answering every request with the status in `status`, read per request.
async fn target(status: Arc<AtomicU16>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let status = status.clone();
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                let mut head = Vec::new();
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match socket.read(&mut buffer).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buffer[..n]),
                    }
                }
                let answer = format!(
                    "HTTP/1.1 {} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    status.load(Ordering::SeqCst)
                );
                let _ = socket.write_all(answer.as_bytes()).await;
            });
        }
    });
    format!("http://127.0.0.1:{port}/base")
}

fn options() -> Options {
    Options {
        read_timeout: Duration::from_secs(1),
        connect_timeout: Duration::from_secs(1),
        idle_ttl: Duration::from_secs(1),
        max_connections_per_target: 4,
        max_queue_per_target: 4,
        max_request_time: Duration::from_secs(1),
        preserve_host: false,
    }
}

async fn wait_for(upstream: &Upstream, count: usize) {
    for _ in 0..100 {
        if upstream.target_count() == count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("expected {count} targets up, have {}", upstream.target_count());
}

#[tokio::test]
async fn a_failing_target_falls_and_rises_again() {
    let good = Arc::new(AtomicU16::new(200));
    let flaky = Arc::new(AtomicU16::new(503));
    let urls = vec![target(good.clone()).await, target(flaky.clone()).await];
    let upstream = Arc::new(Upstream::new(options(), &urls, true).unwrap());
    assert_eq!(upstream.target_count(), 2, "targets start out up");
    let spec = HealthSpec {
        path: "/health".to_owned(),
        interval: Duration::from_millis(50),
        rise: 2,
        fall: 2,
    };
    let monitor = health::start(upstream.clone(), spec);
    wait_for(&upstream, 1).await;
    assert_eq!(upstream.pick().unwrap().uri, urls[0]);
    flaky.store(200, Ordering::SeqCst);
    wait_for(&upstream, 2).await;
    monitor.abort();
}

#[tokio::test]
async fn an_unreachable_target_falls() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let urls = vec![format!("http://127.0.0.1:{port}")];
    let upstream = Arc::new(Upstream::new(options(), &urls, true).unwrap());
    let spec = HealthSpec {
        path: "/health".to_owned(),
        interval: Duration::from_millis(50),
        rise: 2,
        fall: 2,
    };
    let monitor = health::start(upstream.clone(), spec);
    wait_for(&upstream, 0).await;
    assert!(!upstream.has_available_targets());
    monitor.abort();
}

#[tokio::test]
async fn a_200_whose_body_is_cut_short_counts_as_down() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                let _ = socket.read(&mut buffer).await;
                // Ten bytes promised, two sent, then the connection closes
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nok")
                    .await;
            });
        }
    });
    let urls = vec![format!("http://127.0.0.1:{port}")];
    let upstream = Arc::new(Upstream::new(options(), &urls, true).unwrap());
    let spec = HealthSpec {
        path: "/health".to_owned(),
        interval: Duration::from_millis(50),
        rise: 2,
        fall: 2,
    };
    let monitor = health::start(upstream.clone(), spec);
    wait_for(&upstream, 0).await;
    monitor.abort();
}

#[tokio::test]
async fn a_stalled_target_is_not_probed_again_while_its_probe_is_out() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = accepted.clone();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            held.push(socket);
        }
    });
    let urls = vec![format!("http://127.0.0.1:{port}")];
    let upstream = Arc::new(Upstream::new(options(), &urls, true).unwrap());
    let spec = HealthSpec {
        path: "/health".to_owned(),
        interval: Duration::from_millis(10),
        rise: 2,
        fall: 3,
    };
    let monitor = health::start(upstream.clone(), spec);
    tokio::time::sleep(Duration::from_millis(500)).await;
    monitor.abort();
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
}
