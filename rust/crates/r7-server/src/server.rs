//! The listener: hyper's HTTP/1.1 connections, each request handed to the pipeline.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::OwnedSemaphorePermit;

use crate::body::RtBody;
use crate::pipeline;
use crate::reload::{Gateway, SHUTDOWN_GRACE};
use crate::runtime::Runtime;
use crate::stats::{Connected, Served};
use crate::watch::{Activity, Expired, Tracked, Watched};

/// A client connection's place under `max_connections`, and in the count of open ones: a
/// WebSocket tunnel keeps it after hyper lets go of the connection.
#[derive(Clone)]
pub struct ConnectionSlot {
    _held: Arc<(OwnedSemaphorePermit, Connected)>,
}

/// A response, and what the listener counts of the exchange once it has been sent.
pub type Answer = (Response<RtBody>, Option<Served>);

/// Most headers hyper reads before it refuses a request itself; r7's own `max_header_count`
/// refusal comes first for any count up to this.
const HYPER_MAX_HEADERS: usize = 1000;

/// Listeners on `address`, one per worker ([`crate::workers`]): on Linux each its own socket
/// with `SO_REUSEPORT`, the kernel spreading new connections across them; elsewhere one socket
/// that every worker accepts on. Blocking: call before the runtimes start. A port another
/// process holds is refused, as a plain bind refuses it, even one that also set
/// `SO_REUSEPORT`. `backlog` is how many connections wait on each until they are accepted.
pub fn bind(address: &str, count: usize, backlog: i32) -> std::io::Result<Vec<std::net::TcpListener>> {
    use std::net::ToSocketAddrs;
    let mut last = None;
    for addr in address.to_socket_addrs()? {
        match bind_all(addr, count.max(1), backlog) {
            Ok(listeners) => return Ok(listeners),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no address to listen on")))
}

fn listener(addr: SocketAddr, reuse_port: bool, backlog: i32) -> std::io::Result<std::net::TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    // As tokio's bind: a restart does not wait out the old connections' TIME_WAIT
    socket.set_reuse_address(true)?;
    #[cfg(target_os = "linux")]
    socket.set_reuse_port(reuse_port)?;
    #[cfg(not(target_os = "linux"))]
    let _ = reuse_port;
    socket.bind(&addr.into())?;
    socket.listen(backlog)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

#[cfg(target_os = "linux")]
fn bind_all(addr: SocketAddr, count: usize, backlog: i32) -> std::io::Result<Vec<std::net::TcpListener>> {
    let lock = if addr.port() != 0 {
        // Two gateways starting at once could both find the port free and then both join one
        // SO_REUSEPORT group, splitting traffic between them. The first takes a lock named
        // after the port, held as long as it runs, and the second is refused. Abstract unix
        // sockets live in the network namespace, as the port does, and go with the process.
        // Dropped if anything below fails, so a name with several addresses can try the next.
        let lock = port_lock(addr.port())?;
        // SO_REUSEPORT would join another process's group on the port: a plain bind first
        // finds the port taken. Bound only, never listening, so no client connects to it.
        use socket2::{Domain, Protocol, Socket, Type};
        let probe = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
        probe.set_reuse_address(true)?;
        probe.bind(&addr.into())?;
        Some(lock)
    } else {
        None
    };
    let first = listener(addr, true, backlog)?;
    // Port 0: the others take the port the first was given
    let bound = first.local_addr()?;
    let mut all = vec![first];
    for _ in 1..count {
        all.push(listener(bound, true, backlog)?);
    }
    // Never closed from here on: the port is this process's until it exits
    std::mem::forget(lock);
    Ok(all)
}

/// Takes `r7-listen:<port>` for as long as the returned socket is open, or refuses when another
/// process (or an earlier bind in this one) holds it.
#[cfg(target_os = "linux")]
fn port_lock(port: u16) -> std::io::Result<std::os::unix::net::UnixListener> {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr as UnixAddr, UnixListener};
    let name = format!("r7-listen:{port}");
    UnixListener::bind_addr(&UnixAddr::from_abstract_name(name.as_bytes())?).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AddrInUse {
            std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!("port {port} is being listened on by another r7"),
            )
        } else {
            e
        }
    })
}

#[cfg(not(target_os = "linux"))]
fn bind_all(addr: SocketAddr, count: usize, backlog: i32) -> std::io::Result<Vec<std::net::TcpListener>> {
    let first = listener(addr, false, backlog)?;
    let mut all = Vec::with_capacity(count);
    for _ in 1..count {
        all.push(first.try_clone()?);
    }
    all.insert(0, first);
    Ok(all)
}

/// Accepts connections, at most `max_connections` at once: past that, new ones wait in the
/// backlog. A failed accept, such as running out of file descriptors, is retried.
pub async fn serve(listener: TcpListener, runtime: Arc<Runtime>) -> std::io::Result<()> {
    serve_gateway(listener, Gateway::shared(runtime)).await
}

/// As [`serve`], over routes a reload can replace. The listener's own settings (connections,
/// timeouts) are those the gateway started with: server.yaml is not reloaded.
pub async fn serve_gateway(listener: TcpListener, gateway: Arc<Gateway>) -> std::io::Result<()> {
    gateway.current().start_health_checks();
    let open = gateway.connection_places();
    let listener_stats = gateway.current().shared.listener.clone();
    let stopping = gateway.stopping();
    tokio::pin!(stopping);
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            () = stopping.as_mut() => break,
        };
        let Ok((stream, peer)) = accepted else {
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        };
        // Accepted first, then placed: a listener waiting for a place holds one connection,
        // never a place another listener's client needs. At most one connection per listener
        // waits here past max_connections; the rest stay in the backlog.
        let permit = tokio::select! {
            permit = open.clone().acquire_owned() => permit,
            () = stopping.as_mut() => break,
        };
        let Ok(permit) = permit else { break };
        tokio::spawn(connection(
            gateway.clone(),
            stream,
            peer,
            ConnectionSlot {
                _held: Arc::new((permit, Connected::new(&listener_stats))),
            },
        ));
    }
    drop(listener);
    gateway.drained(SHUTDOWN_GRACE).await;
    Ok(())
}

/// What a listener asks of its connections.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_connections: usize,
    pub idle_timeout: Duration,
    pub request_parse_timeout: Duration,
    pub max_header_count: usize,
    pub max_head_bytes: u64,
}

async fn connection(gateway: Arc<Gateway>, stream: TcpStream, peer: SocketAddr, slot: ConnectionSlot) {
    // The listener's settings, copied: the connection must not keep these routes alive past a
    // reload (each request takes the routes in service when it comes)
    let limits = gateway.current().settings.limits();
    let stopping = gateway.stopping();
    let peer = crate::remote::Peer::new(peer);
    serve_connection(stream, limits, stopping, move |request: Request<Incoming>| {
        // Each request runs to its end on the routes in service when it came
        let rt = gateway.current();
        // Only a request that asks to switch protocols can take the connection's place with it
        let slot = request
            .headers()
            .contains_key(http::header::UPGRADE)
            .then(|| slot.clone());
        let peer = peer.clone();
        async move { pipeline::handle(&rt, request, peer, slot).await }
    })
    .await;
}

/// The longest a client may take nothing of its answer, whatever the idle timeout: about how long
/// Linux keeps sending to a peer that no longer acknowledges anything (`tcp_retries2`).
#[cfg(any(target_os = "linux", target_os = "android"))]
const MAX_UNTAKEN: Duration = Duration::from_secs(15 * 60);

/// Serves one connection until it ends, one of its clocks does, or `stopping` does: the request
/// being served is then answered, and nothing after it.
pub async fn serve_connection<F>(
    stream: TcpStream,
    limits: Limits,
    stopping: impl Future<Output = ()>,
    answer: impl Fn(Request<Incoming>) -> F,
) where
    F: Future<Output = Answer>,
{
    let _ = stream.set_nodelay(true);
    // The idle timeout also covers a client that takes nothing of its answer. The kernel keeps
    // that clock, as only it sees such a client apart from a slow one: what the socket accepts
    // from r7 moves in steps of up to megabytes. Under a longer idle timeout, a client that is
    // gone is still not waited for longer than Linux does without this
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Err(e) = socket2::SockRef::from(&stream).set_tcp_user_timeout(Some(limits.idle_timeout.min(MAX_UNTAKEN))) {
        tracing::debug!("No limit on how long a client may take none of its answer: {e}");
    }
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .max_headers(HYPER_MAX_HEADERS.max(limits.max_header_count + 1))
        .max_buf_size((limits.max_head_bytes as usize).saturating_mul(4).max(64 * 1024))
        // With a timer, hyper reads heads under its own 30 s timeout unless told not to: the
        // watchdog below keeps both of r7's clocks
        .header_read_timeout(None)
        // A client that sends its request and then shuts its side (`nc -N`, some HTTP/1.0
        // clients) still gets the answer, as from Java: a FIN only says nothing more is coming
        .half_close(true);
    let activity = Activity::new();
    let watched = activity.clone();
    let service = service_fn(move |request: Request<Incoming>| {
        let activity = watched.clone();
        activity.begin();
        let answered = answer(request);
        async move {
            let (response, served) = answered.await;
            Ok::<_, Infallible>(response.map(|body| Tracked::wrap(body, activity, served)))
        }
    });
    let connection = builder
        .serve_connection(TokioIo::new(Watched::new(stream, activity.clone())), service)
        .with_upgrades();
    // One timer for the connection's life, moved only when a clock must run out sooner
    let clock = tokio::time::sleep(limits.idle_timeout);
    tokio::pin!(connection, stopping, clock);
    let limits = (limits.idle_timeout, limits.request_parse_timeout);
    let mut stopped = false;
    loop {
        tokio::select! {
            // The clocks after the connection, so that they see what it just read
            biased;
            _ = connection.as_mut() => return,
            expired = std::future::poll_fn(|cx| activity.poll_expired(limits, clock.as_mut(), cx)) => match expired {
                // Idle: nothing is lost by closing. A stalled head: dropped, as Java closes it.
                Expired::Idle => {
                    connection.as_mut().graceful_shutdown();
                    let _ = connection.as_mut().await;
                    return;
                }
                Expired::Head => return,
            },
            () = stopping.as_mut(), if !stopped => {
                stopped = true;
                connection.as_mut().graceful_shutdown();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One connection served with these clocks, every request answered `ok`; ends when the
    /// connection does.
    async fn serve_one(idle: Duration, head: Duration) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        serve_one_answering(b"ok", idle, head).await
    }

    async fn serve_one_answering(
        body: &'static [u8],
        idle: Duration,
        head: Duration,
    ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let served = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            socket2::SockRef::from(&stream).set_send_buffer_size(BUFFER).unwrap();
            let limits = Limits {
                max_connections: 1,
                idle_timeout: idle,
                request_parse_timeout: head,
                max_header_count: 100,
                max_head_bytes: 8192,
            };
            serve_connection(stream, limits, std::future::pending(), |_| async {
                (Response::new(crate::body::full(body)), None)
            })
            .await;
        });
        (address, served)
    }

    /// Sends a whole request and reads its answer.
    async fn ask(client: &mut TcpStream) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        client.write_all(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n").await.unwrap();
        let mut answer = Vec::new();
        while !answer.ends_with(b"\r\n\r\nok") {
            let mut buf = [0; 1024];
            let n = client.read(&mut buf).await.unwrap();
            assert!(n > 0, "closed before the answer: {}", String::from_utf8_lossy(&answer));
            answer.extend_from_slice(&buf[..n]);
        }
    }

    /// How long after `since` the server closed the connection; panics if it is still open
    /// after `limit`.
    async fn closed_after(client: &mut TcpStream, since: std::time::Instant, limit: Duration) -> Duration {
        use tokio::io::AsyncReadExt;
        let read = tokio::time::timeout(limit, client.read(&mut [0; 64])).await;
        assert!(matches!(read, Ok(Ok(0) | Err(_))), "still open: {read:?}");
        since.elapsed()
    }

    #[tokio::test]
    async fn a_head_started_on_a_kept_alive_connection_runs_out_on_the_head_clock() {
        use tokio::io::AsyncWriteExt;
        let (idle, head) = (Duration::from_secs(10), Duration::from_millis(400));
        let (address, served) = serve_one(idle, head).await;
        let mut client = TcpStream::connect(address).await.unwrap();
        ask(&mut client).await;
        // Half a head, and then nothing: no more bytes arrive to wake the connection
        client.write_all(b"GET / HTTP/1.1\r\nHost: a").await.unwrap();
        let sent = std::time::Instant::now();
        let after = closed_after(&mut client, sent, Duration::from_secs(5)).await;
        assert!(after >= head - Duration::from_millis(50), "closed early: {after:?}");
        served.await.unwrap();
    }

    #[tokio::test]
    async fn a_request_moves_the_idle_clock_on_and_it_still_runs_out() {
        let (idle, head) = (Duration::from_millis(1000), Duration::from_millis(300));
        let (address, served) = serve_one(idle, head).await;
        let mut client = TcpStream::connect(address).await.unwrap();
        ask(&mut client).await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        // The idle clock now ends later than the timer set after the first answer
        ask(&mut client).await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        // Past the first answer's deadline, and the connection is still there
        ask(&mut client).await;
        let last = std::time::Instant::now();
        let after = closed_after(&mut client, last, Duration::from_secs(5)).await;
        assert!(after >= idle - Duration::from_millis(50), "closed early: {after:?}");
        served.await.unwrap();
    }

    /// What the sockets of a large answer may hold, so that the server has to wait for its client.
    const BUFFER: usize = 256 * 1024;

    #[cfg(target_os = "linux")]
    async fn connect_with_small_buffer(address: SocketAddr) -> TcpStream {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(BUFFER as u32).unwrap();
        socket.connect(address).await.unwrap()
    }

    #[cfg(target_os = "linux")]
    static LARGE: [u8; 32 << 20] = [b'x'; 32 << 20];

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_client_that_takes_nothing_of_its_answer_is_let_go() {
        use tokio::io::AsyncWriteExt;
        let idle = Duration::from_secs(1);
        let (address, served) = serve_one_answering(&LARGE, idle, idle).await;
        let mut client = connect_with_small_buffer(address).await;
        client.write_all(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n").await.unwrap();
        let sent = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(10), served)
            .await
            .expect("the connection is still held")
            .unwrap();
        assert!(sent.elapsed() >= idle, "closed early: {:?}", sent.elapsed());
        drop(client);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_client_that_takes_its_answer_slowly_gets_all_of_it() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let idle = Duration::from_secs(1);
        let (address, served) = serve_one_answering(&LARGE, idle, idle).await;
        let mut client = connect_with_small_buffer(address).await;
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(client.read_u8().await.unwrap());
        }
        let mut buf = vec![0; 4 << 20];
        let mut got = 0;
        loop {
            // Reads far apart, over a time several times the clock's
            tokio::time::sleep(idle / 2).await;
            let mut filled = 0;
            while filled < buf.len() {
                let n = client.read(&mut buf[filled..]).await.unwrap();
                if n == 0 {
                    break;
                }
                filled += n;
            }
            got += filled;
            if filled < buf.len() {
                break;
            }
        }
        assert_eq!(got, LARGE.len());
        served.await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_second_gateway_on_the_port_is_refused_even_before_the_first_listens() {
        // A free port, found and released
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let _first = port_lock(port).expect("the first gateway takes the port");
        let second = bind(&format!("127.0.0.1:{port}"), 2, 16).expect_err("the second is refused");
        assert_eq!(second.kind(), std::io::ErrorKind::AddrInUse);
        assert!(second.to_string().contains("another r7"), "{second}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_attempt_gives_the_port_lock_back() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = taken.local_addr().unwrap();
        // As a name whose first address is taken and whose second is not
        bind_all(addr, 2, 16).expect_err("the address is taken");
        let next = SocketAddr::from(([127, 0, 0, 2], addr.port()));
        assert_eq!(bind_all(next, 2, 16).expect("the next address is free").len(), 2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn as_many_connections_wait_as_the_backlog_says() {
        let waiting = |backlog: i32| {
            let listeners = bind("127.0.0.1:0", 1, backlog).unwrap();
            let addr = listeners[0].local_addr().unwrap();
            (0..20)
                .map_while(|_| std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(200)).ok())
                .collect::<Vec<_>>()
                .len()
        };
        // Linux lets one more in than it is told
        assert_eq!(waiting(3), 4);
        assert_eq!(waiting(50), 20);
    }

    #[test]
    fn every_worker_listens_on_the_one_port_and_a_taken_port_is_refused() {
        let listeners = bind("127.0.0.1:0", 3, 16).unwrap();
        assert_eq!(listeners.len(), 3);
        let port = listeners[0].local_addr().unwrap().port();
        assert!(listeners.iter().all(|l| l.local_addr().unwrap().port() == port));
        let taken = format!("127.0.0.1:{port}");
        assert_eq!(
            bind(&taken, 2, 16).unwrap_err().kind(),
            std::io::ErrorKind::AddrInUse,
            "another process's port, even one bound with SO_REUSEPORT"
        );
        drop(listeners);
        let plain = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = plain.local_addr().unwrap().to_string();
        assert_eq!(bind(&taken, 1, 16).unwrap_err().kind(), std::io::ErrorKind::AddrInUse);
    }
}
