//! Idle upstream connections: kept for `proxy.ttl`, then closed, whether or not requests come.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use r7_server::upstream::{Options, Target, Upstream};
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

const TTL: Duration = Duration::from_millis(600);

/// A target that never closes a connection, and how many it has open.
async fn target() -> (Upstream, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let open = Arc::new(AtomicUsize::new(0));
    let count = open.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let count = count.clone();
            count.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                while matches!(socket.read(&mut [0; 64]).await, Ok(1..)) {}
                count.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    let options = Options {
        read_timeout: Duration::from_secs(5),
        connect_timeout: Duration::from_secs(5),
        idle_ttl: TTL,
        max_connections_per_target: 4,
        max_queue_per_target: 4,
        max_request_time: Duration::from_secs(5),
        preserve_host: false,
    };
    (Upstream::new(options, &[url], true).unwrap(), open)
}

/// A connection from the pool, or a new one, and whether it was reused.
async fn acquire(upstream: &Upstream) -> (Arc<Target>, r7_server::upstream::Conn) {
    let target = upstream.targets()[0].clone();
    let deadline = Instant::now() + Duration::from_secs(5);
    let conn = target.acquire(&upstream.options, deadline).await.ok().unwrap();
    (target, conn)
}

async fn wait_for(open: &AtomicUsize, count: usize) {
    for _ in 0..500 {
        if open.load(Ordering::SeqCst) == count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("expected {count} connections, have {}", open.load(Ordering::SeqCst));
}

#[tokio::test]
async fn idle_connections_are_closed_at_their_ttl() {
    let (upstream, open) = target().await;
    // Twice: a pool that has run empty is watched again
    for _ in 0..2 {
        let (target, one) = acquire(&upstream).await;
        let (_, other) = acquire(&upstream).await;
        assert!(!one.reused && !other.reused);
        wait_for(&open, 2).await;
        let released = Instant::now();
        target.release(one.sender);
        target.release(other.sender);
        wait_for(&open, 0).await;
        assert!(released.elapsed() >= TTL, "closed after {:?}", released.elapsed());
    }
}

#[tokio::test]
async fn a_connection_in_use_outlives_the_idle_ones() {
    let (upstream, open) = target().await;
    let (target, busy) = acquire(&upstream).await;
    let (_, spare) = acquire(&upstream).await;
    target.release(spare.sender);
    target.release(busy.sender);
    // Requests one after another take the most recently used connection, never the other
    let begun = Instant::now();
    while begun.elapsed() < TTL * 2 {
        let (target, conn) = acquire(&upstream).await;
        assert!(conn.reused);
        tokio::time::sleep(TTL / 12).await;
        target.release(conn.sender);
    }
    assert_eq!(open.load(Ordering::SeqCst), 1, "the other was closed meanwhile");
    wait_for(&open, 0).await;
}

#[tokio::test]
async fn a_target_that_is_gone_keeps_no_connection() {
    let (upstream, open) = target().await;
    let (target, conn) = acquire(&upstream).await;
    wait_for(&open, 1).await;
    target.release(conn.sender);
    let released = Instant::now();
    drop((target, upstream));
    wait_for(&open, 0).await;
    assert!(released.elapsed() < TTL, "waited for the ttl");
}
