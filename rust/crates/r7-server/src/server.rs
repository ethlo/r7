//! The listener: hyper's HTTP/1.1 connections, each request handed to the pipeline.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::pipeline;
use crate::runtime::Runtime;
use crate::watch::{Activity, Expired, Tracked, Watched};

/// A client connection's place under `max_connections`: a WebSocket tunnel keeps it after
/// hyper lets go of the connection.
#[derive(Clone)]
pub struct ConnectionSlot(pub Arc<OwnedSemaphorePermit>);

/// Most headers hyper reads before it refuses a request itself; r7's own `max_header_count`
/// refusal comes first for any count up to this.
const HYPER_MAX_HEADERS: usize = 1000;

/// Accepts connections, at most `max_connections` at once: past that, new ones wait in the
/// backlog. A failed accept, such as running out of file descriptors, is retried.
pub async fn serve(listener: TcpListener, runtime: Arc<Runtime>) -> std::io::Result<()> {
    runtime.start_health_checks();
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
        tokio::spawn(connection(runtime, stream, peer, ConnectionSlot(Arc::new(permit))));
    }
}

async fn connection(runtime: Arc<Runtime>, stream: TcpStream, peer: SocketAddr, slot: ConnectionSlot) {
    let _ = stream.set_nodelay(true);
    let settings = &runtime.settings;
    let (idle, head) = (settings.idle_timeout, settings.request_parse_timeout);
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .title_case_headers(true)
        .max_headers(HYPER_MAX_HEADERS.max(settings.max_header_count + 1))
        .max_buf_size((settings.max_head_bytes as usize).saturating_mul(4).max(64 * 1024))
        // With a timer, hyper reads heads under its own 30 s timeout unless told not to: the
        // watchdog below keeps both of r7's clocks
        .header_read_timeout(None);
    let activity = Activity::new();
    let rt = runtime.clone();
    let watched = activity.clone();
    let service = service_fn(move |mut request: hyper::Request<hyper::body::Incoming>| {
        let rt = rt.clone();
        let activity = watched.clone();
        request.extensions_mut().insert(slot.clone());
        activity.begin();
        async move {
            let response = pipeline::handle(&rt, request, peer).await;
            Ok::<_, Infallible>(response.map(|body| Tracked::wrap(body, activity)))
        }
    });
    let connection = builder
        .serve_connection(TokioIo::new(Watched::new(stream, activity.clone())), service)
        .with_upgrades();
    tokio::pin!(connection);
    loop {
        let wait = match activity.check(idle, head) {
            Ok(wait) => wait,
            // Idle: nothing is lost by closing. A stalled head: dropped, as Java closes it.
            Err(Expired::Idle) => {
                connection.as_mut().graceful_shutdown();
                let _ = connection.as_mut().await;
                return;
            }
            Err(Expired::Head) => return,
        };
        tokio::select! {
            _ = connection.as_mut() => return,
            () = tokio::time::sleep(wait) => {}
            () = activity.head_begun() => {}
        }
    }
}
