//! The listener: hyper's HTTP/1.1 connections, each request handed to the pipeline.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::pipeline;
use crate::runtime::Runtime;

/// Most headers hyper reads before it refuses a request itself; r7's own `max_header_count`
/// refusal comes first for any count up to this.
const HYPER_MAX_HEADERS: usize = 1000;

/// Accepts connections, at most `max_connections` at once: past that, new ones wait in the
/// backlog. A failed accept, such as running out of file descriptors, is retried.
pub async fn serve(listener: TcpListener, runtime: Arc<Runtime>) -> std::io::Result<()> {
    let open = Arc::new(Semaphore::new(
        runtime.settings.max_connections.clamp(1, Semaphore::MAX_PERMITS),
    ));
    loop {
        let Ok(permit) = open.clone().acquire_owned().await else {
            return Ok(());
        };
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
        };
        let runtime = runtime.clone();
        tokio::spawn(async move {
            connection(runtime, stream, peer).await;
            drop(permit);
        });
    }
}

async fn connection(runtime: Arc<Runtime>, stream: TcpStream, peer: SocketAddr) {
    let _ = stream.set_nodelay(true);
    let settings = &runtime.settings;
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .title_case_headers(true)
        .max_headers(HYPER_MAX_HEADERS.max(settings.max_header_count + 1))
        .max_buf_size((settings.max_head_bytes as usize).saturating_mul(4).max(64 * 1024))
        .header_read_timeout(settings.request_parse_timeout);
    let rt = runtime.clone();
    let service = service_fn(move |request| {
        let rt = rt.clone();
        async move { Ok::<_, Infallible>(pipeline::handle(&rt, request, peer).await) }
    });
    let _ = builder
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades()
        .await;
}
