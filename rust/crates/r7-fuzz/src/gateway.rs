//! A gateway serving compat/http's routes, its upstream answering every request, and raw bytes
//! sent to it on a fresh connection.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};

/// Longer than any timeout in compat/http's server.yaml would let a connection live once the
/// client has nothing more to send
const ANSWER_DEADLINE: Duration = Duration::from_secs(10);

const GATEWAY_THREADS: &str = "r7-fuzz-gateway";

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

fn gateway() -> SocketAddr {
    static GATEWAY: OnceLock<SocketAddr> = OnceLock::new();
    *GATEWAY.get_or_init(|| {
        // A panic anywhere in the gateway, its tasks included, is the finding: Tokio would
        // otherwise catch it and only drop the connection
        let report = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            report(info);
            if std::thread::current().name() == Some(GATEWAY_THREADS) {
                std::process::abort();
            }
        }));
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
        let upstream_port = upstream.local_addr().expect("address").port();
        let address = gateway.local_addr().expect("address");
        // Ports nothing listens on: the dead target, and management (not served yet)
        let free = || {
            let socket = bind(&runtime);
            socket.local_addr().expect("address").port()
        };
        let dead_port = free();
        let management_port = free();

        let work = std::env::temp_dir().join(format!("r7-fuzz-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&work);
        let static_dir = work.join("static");
        copy_dir(&compat_http().join("static"), &static_dir);
        let env: HashMap<&str, String> = HashMap::from([
            ("COMPAT_GATEWAY_PORT", address.port().to_string()),
            ("COMPAT_MANAGEMENT_PORT", management_port.to_string()),
            ("COMPAT_UPSTREAM_PORT", upstream_port.to_string()),
            ("COMPAT_DEAD_PORT", dead_port.to_string()),
            ("COMPAT_WORK_DIR", work.display().to_string()),
            ("COMPAT_STATIC_DIR", static_dir.display().to_string()),
        ]);
        let routes_path = compat_http().join("routes.yaml");
        let server_path = compat_http().join("server.yaml");
        let routes = std::fs::read_to_string(&routes_path).expect("routes.yaml");
        let server = std::fs::read_to_string(&server_path).expect("server.yaml");
        let lookup = |name: &str| env.get(name).cloned();
        let gateway_runtime =
            r7_server::runtime::Runtime::load((&routes_path, &routes), (&server_path, Some(&server)), &lookup)
                .expect("compat/http loads");

        runtime.spawn(serve_upstream(upstream));
        runtime.spawn(async move {
            let _ = r7_server::server::serve(gateway, Arc::new(gateway_runtime)).await;
        });
        // The runtime lives as long as the process
        std::mem::forget(runtime);
        address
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
    let address = gateway();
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
