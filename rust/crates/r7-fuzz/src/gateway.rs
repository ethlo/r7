//! A gateway serving compat/http's routes, its upstream answering every request, and raw bytes
//! sent to it on a fresh connection.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Once, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use r7_server::management::Management;
use r7_server::reload::Gateway;

/// Longer than any timeout in compat/http's server.yaml would let a connection live once the
/// client has nothing more to send
const ANSWER_DEADLINE: Duration = Duration::from_secs(10);

pub const GATEWAY_THREADS: &str = "r7-fuzz-gateway";

pub fn compat_http() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../compat/http")
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("static dir");
    for entry in std::fs::read_dir(from).expect("compat static").flatten() {
        let target = to.join(entry.file_name());
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("copy");
        }
    }
}

/// What compat/http's routes.yaml and server.yaml refer to, in a directory of this process's own
pub fn compat_env(name: &str, gateway_port: u16, upstream_port: u16) -> HashMap<&'static str, String> {
    // Ports nothing listens on: the dead target, and management (served on another)
    let free = || {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        socket.local_addr().expect("address").port()
    };
    let (dead_port, management_port) = (free(), free());
    let work = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let static_dir = work.join("static");
    copy_dir(&compat_http().join("static"), &static_dir);
    HashMap::from([
        ("COMPAT_GATEWAY_PORT", gateway_port.to_string()),
        ("COMPAT_MANAGEMENT_PORT", management_port.to_string()),
        ("COMPAT_UPSTREAM_PORT", upstream_port.to_string()),
        ("COMPAT_DEAD_PORT", dead_port.to_string()),
        ("COMPAT_WORK_DIR", work.display().to_string()),
        ("COMPAT_STATIC_DIR", static_dir.display().to_string()),
    ])
}

pub struct Served {
    gateway: SocketAddr,
    pub management: SocketAddr,
    pub report: Arc<Management>,
}

/// A panic anywhere in a gateway, its tasks included, is the finding: Tokio or the gateway itself
/// would otherwise catch it, and drop the connection or answer 500.
pub fn abort_on_a_gateway_s_panic() {
    static SET: Once = Once::new();
    SET.call_once(|| {
        let report = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            report(info);
            if std::thread::current().name() == Some(GATEWAY_THREADS) {
                std::process::abort();
            }
        }));
    });
}

pub fn served() -> &'static Served {
    static SERVED: OnceLock<Served> = OnceLock::new();
    SERVED.get_or_init(|| {
        abort_on_a_gateway_s_panic();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name(GATEWAY_THREADS)
            .enable_all()
            .build()
            .expect("runtime");
        let bind = |runtime: &tokio::runtime::Runtime| {
            runtime
                .block_on(tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))))
                .expect("bind")
        };
        let upstream = bind(&runtime);
        let gateway = bind(&runtime);
        let management_listener = bind(&runtime);
        let upstream_port = upstream.local_addr().expect("address").port();
        let address = gateway.local_addr().expect("address");
        let env = compat_env("r7-fuzz", address.port(), upstream_port);
        let routes_path = compat_http().join("routes.yaml");
        let server_path = compat_http().join("server.yaml");
        let routes = std::fs::read_to_string(&routes_path).expect("routes.yaml");
        let server = std::fs::read_to_string(&server_path).expect("server.yaml");
        let lookup = |name: &str| env.get(name).cloned();
        let gateway_runtime =
            r7_server::runtime::Runtime::load((&routes_path, &routes), (&server_path, Some(&server)), &lookup)
                .expect("compat/http loads");

        let config = r7_config::server::load(&server_path, Some(&server), &lookup).expect("server.yaml loads");
        let started = std::time::SystemTime::now();
        let fixed = r7_server::report::Fixed::new(&config, Some(&server_path), &routes_path, started, &lookup);
        let shared = Gateway::shared(Arc::new(gateway_runtime));
        let management = Management::new(shared.clone(), &config, fixed, &lookup).expect("the management port");
        let management = Arc::new(management);
        let addresses = Served {
            gateway: address,
            management: management_listener.local_addr().expect("address"),
            report: management.clone(),
        };

        runtime.spawn(serve_upstream(upstream));
        runtime.spawn(async move {
            let _ = r7_server::server::serve_gateway(gateway, shared).await;
        });
        runtime.spawn(management.serve(management_listener));
        // The runtime lives as long as the process
        std::mem::forget(runtime);
        addresses
    })
}

/// Answers every request with a short body, after reading the request's own.
async fn serve_upstream(listener: tokio::net::TcpListener) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        tokio::spawn(async move {
            let service = hyper::service::service_fn(|request: hyper::Request<hyper::body::Incoming>| async move {
                let _ = request.into_body().collect().await;
                Ok::<_, std::convert::Infallible>(hyper::Response::new(Full::new(Bytes::from_static(b"ok"))))
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                .with_upgrades()
                .await;
        });
    }
}

/// Sends `data` on a new connection and reads until the gateway closes it. The gateway must
/// answer with an HTTP/1 status line or close without a word, and must not hold the connection
/// open once the client is done. The answer, as read.
pub fn request(data: &[u8]) -> Vec<u8> {
    ask(served().gateway, data)
}

/// As [`request`], of whichever port of r7's this is.
pub fn ask(address: SocketAddr, data: &[u8]) -> Vec<u8> {
    let mut stream = TcpStream::connect(address).expect("connect");
    let _ = stream.set_write_timeout(Some(ANSWER_DEADLINE));
    // The gateway may answer and close before reading it all
    let _ = stream.write_all(data);
    let _ = stream.shutdown(Shutdown::Write);
    let started = Instant::now();
    let mut answer = Vec::new();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let left = ANSWER_DEADLINE.saturating_sub(started.elapsed());
        assert!(
            !left.is_zero(),
            "the gateway kept the connection open with nothing to read"
        );
        let _ = stream.set_read_timeout(Some(left));
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => answer.extend_from_slice(&buffer[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => break,
            // libFuzzer's own timers
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                panic!("the gateway kept the connection open with nothing to read")
            }
            Err(e) => panic!("reading the answer: {e}"),
        }
    }
    assert!(
        answer.is_empty() || answer.starts_with(b"HTTP/1."),
        "an answer that is not HTTP/1: {:?}",
        String::from_utf8_lossy(&answer[..answer.len().min(80)])
    );
    answer
}
