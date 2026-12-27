//! `r7-training <r7> <r7-tailer> <directory>`: runs the gateway and then the tailer on the work the
//! profile-guided build of the images optimises them for (`Dockerfile.rust`). Both are builds that
//! write a profile when they end.
//!
//! The requests are those of the benchmark: a browser's page, an API's GET and POST. They go
//! through routes that journal nothing, metadata and everything, plain and with filters. Any answer
//! or exit that is not as expected fails the build, so this is also a first test of the binaries on
//! the machine they are built for.

use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1::{SendRequest, handshake};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use rustix::process::{Pid, Signal, kill_process};
use tokio::net::{TcpListener, TcpStream};

/// Killed if something fails before it is asked to stop.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

type Problem = Box<dyn std::error::Error + Send + Sync>;

const CONNECTIONS: usize = 32;
/// Of each kind of request on each route, on each connection.
const ROUNDS: usize = 60;
/// Paths of the routes in [`ROUTES`], and whether they are journaled.
const PATHS: [(&str, bool); 6] = [
    ("/none", false),
    ("/none-filtered", false),
    ("/metadata", true),
    ("/metadata-filtered", true),
    ("/full", true),
    ("/full-filtered", true),
];
const PATIENCE: Duration = Duration::from_secs(120);

const BROWSER: &[(&str, &str)] = &[
    ("Host", "app.example.com"),
    (
        "User-Agent",
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36",
    ),
    (
        "Accept",
        "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8",
    ),
    ("Accept-Encoding", "gzip, deflate, br, zstd"),
    ("Accept-Language", "en-GB,en-US;q=0.9,en;q=0.8,nb;q=0.7"),
    ("Cache-Control", "no-cache"),
    ("Pragma", "no-cache"),
    (
        "Sec-Ch-Ua",
        "\"Chromium\";v=\"141\", \"Not?A_Brand\";v=\"24\", \"Google Chrome\";v=\"141\"",
    ),
    ("Sec-Ch-Ua-Mobile", "?0"),
    ("Sec-Ch-Ua-Platform", "\"Linux\""),
    ("Sec-Fetch-Dest", "document"),
    ("Sec-Fetch-Mode", "navigate"),
    ("Sec-Fetch-Site", "none"),
    ("Sec-Fetch-User", "?1"),
    ("Upgrade-Insecure-Requests", "1"),
    ("Cookie", "session=0123456789abcdef; theme=dark; consent=all"),
    ("Referer", "https://app.example.com/dashboard"),
    ("X-Forwarded-For", "203.0.113.42"),
    ("X-Forwarded-Proto", "https"),
];
const API: &[(&str, &str)] = &[
    ("Host", "api.example.com"),
    ("User-Agent", "orders-client/2.3"),
    ("Accept", "application/json"),
    ("Accept-Encoding", "gzip"),
    ("Authorization", "Bearer not-a-token"),
    ("X-Request-Source", "mobile"),
    ("X-Forwarded-For", "203.0.113.42"),
    ("X-Forwarded-Proto", "https"),
];

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [gateway, tailer, dir] = args.as_slice() else {
        eprintln!("Usage: r7-training <r7> <r7-tailer> <directory>");
        return ExitCode::from(2);
    };
    match train(gateway, tailer, Path::new(dir)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("training failed: {e}");
            ExitCode::FAILURE
        }
    }
}

fn train(gateway: &str, tailer: &str, dir: &Path) -> Result<(), Problem> {
    std::fs::create_dir_all(dir)?;
    let journaled = tokio::runtime::Runtime::new()?.block_on(drive(gateway, dir))?;
    let archive = "warc: {output_dir: warc, cdxj_index: true, exchanges: all}\njson: {bodies: inline}\n";
    let bodies = "warc: {enabled: false}\njson: {bodies: files, body_files: {output_dir: bodies}}\n";
    for (name, outputs) in [("archive", archive), ("bodies", bodies)] {
        tail(tailer, dir, name, outputs, journaled)?;
    }
    Ok(())
}

/// Sends the gateway its requests, and says how many of them it journaled.
async fn drive(gateway: &str, dir: &Path) -> Result<usize, Problem> {
    let upstream = TcpListener::bind("127.0.0.1:0").await?;
    std::fs::write(dir.join("routes.yaml"), routes(upstream.local_addr()?))?;
    let [port, management] = free_ports().await?;
    let server = format!(
        "server: {{host: 127.0.0.1, port: {port}}}\nmanagement: {{port: {management}}}\nstorage:\n  work_dir: journals\n  journal_security: {{fingerprint_key: only-for-training-not-in-any-image}}\n"
    );
    std::fs::write(dir.join("server.yaml"), server)?;
    tokio::spawn(serve(upstream));

    let mut running = Running(Command::new(gateway).current_dir(dir).spawn()?);
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let begun = Instant::now();
    while TcpStream::connect(address).await.is_err() {
        if running.0.try_wait()?.is_some() || begun.elapsed() > PATIENCE {
            return Err("the gateway did not start".into());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let clients: Vec<_> = (0..CONNECTIONS).map(|_| tokio::spawn(client(address))).collect();
    let mut journaled = 0;
    for client in clients {
        journaled += client.await??;
    }
    println!(
        "{} requests in {:?}, {journaled} of them journaled",
        CONNECTIONS * ROUNDS * PATHS.len() * 3,
        begun.elapsed()
    );
    // The management port too, but as rarely as a scraper asks
    let metrics = TcpStream::connect(("127.0.0.1", management)).await?;
    let (mut sender, connection) = handshake(TokioIo::new(metrics)).await?;
    tokio::spawn(connection);
    for path in ["/metrics", "/health"] {
        exchange(
            &mut sender,
            Method::GET,
            path,
            &[("Host", "localhost")],
            "",
            StatusCode::OK,
        )
        .await?;
    }
    stop(running)?;
    Ok(journaled)
}

fn routes(upstream: SocketAddr) -> String {
    let mut routes = String::from("filters:\n  - SimpleMetrics\nroutes:\n");
    for (path, _) in PATHS {
        let name = &path[1..];
        let level = name.trim_end_matches("-filtered").to_uppercase();
        routes += &format!(
            "  - id: {name}\n    match:\n      - PathPrefix: {{prefix: {path}/}}\n    upstream:\n      targets:\n        - url: http://{upstream}\n    journal:\n      request: {{level: {level}}}\n      response: {{level: {level}}}\n"
        );
        if name.ends_with("-filtered") {
            routes += "    filters:\n      - StripPathPrefix: {parts: 1}\n      - AddCorrelationId\n      - AddRequestHeader: {name: X-Gateway-Routed, value: \"true\"}\n      - RemoveRequestHeader: {name: X-Request-Source}\n      - SetResponseHeader: {name: X-Frame-Options, value: DENY}\n";
        }
    }
    routes
}

/// Two, held at the same time so that they differ.
async fn free_ports() -> Result<[u16; 2], Problem> {
    let (one, other) = (
        TcpListener::bind("127.0.0.1:0").await?,
        TcpListener::bind("127.0.0.1:0").await?,
    );
    Ok([one.local_addr()?.port(), other.local_addr()?.port()])
}

/// One kept-alive connection's requests, and how many of them were journaled.
async fn client(address: SocketAddr) -> Result<usize, Problem> {
    let stream = TcpStream::connect(address).await?;
    stream.set_nodelay(true)?;
    let (mut sender, connection) = handshake(TokioIo::new(stream)).await?;
    tokio::spawn(connection);
    let order = order(6);
    let mut journaled = 0;
    for round in 0..ROUNDS {
        for (path, journal) in PATHS {
            let page = format!("{path}/pages/{round}?tab=overview&page={round}");
            exchange(&mut sender, Method::GET, &page, BROWSER, "", StatusCode::OK).await?;
            let orders = format!("{path}/api/orders?customer=1{round:04}&limit=20");
            exchange(&mut sender, Method::GET, &orders, API, "", StatusCode::OK).await?;
            let orders = format!("{path}/api/orders");
            exchange(&mut sender, Method::POST, &orders, API, &order, StatusCode::CREATED).await?;
            journaled += if journal { 3 } else { 0 };
        }
    }
    Ok(journaled)
}

async fn exchange(
    sender: &mut SendRequest<Full<Bytes>>,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
    expected: StatusCode,
) -> Result<(), Problem> {
    let mut request = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    if !body.is_empty() {
        request = request.header("Content-Type", "application/json");
    }
    let request = request.body(Full::from(body.to_owned()))?;
    // The end of an answer can be read before its connection, on another thread, takes a request
    tokio::time::timeout(PATIENCE, sender.ready()).await??;
    let response = tokio::time::timeout(PATIENCE, sender.send_request(request)).await??;
    let status = response.status();
    let body = response.into_body().collect().await?.to_bytes();
    if status != expected || body.is_empty() {
        return Err(format!("{path}: {status} with {} bytes", body.len()).into());
    }
    Ok(())
}

/// The upstream: 8 KB of HTML, 2 KB of JSON, or the receipt of a POST.
async fn serve(listener: TcpListener) {
    let page: Bytes = format!(
        "<!doctype html><title>Overview</title>{}",
        "<li class=\"row\"><a href=\"/orders/1\">Order</a> shipped</li>\n".repeat(136)
    )
    .into();
    let orders: Bytes = format!("[{0},{0}]", order(6)).into();
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        let _ = stream.set_nodelay(true);
        let (page, orders) = (page.clone(), orders.clone());
        let service = service_fn(move |request| answer(request, page.clone(), orders.clone()));
        tokio::spawn(hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service));
    }
}

async fn answer(request: Request<Incoming>, page: Bytes, orders: Bytes) -> Result<Response<Full<Bytes>>, hyper::Error> {
    let (parts, body) = request.into_parts();
    body.collect().await?;
    let (status, media_type, body) = if parts.method == Method::POST {
        (
            StatusCode::CREATED,
            "application/json",
            Bytes::from_static(b"{\"id\":1001}"),
        )
    } else if parts.uri.path().contains("/api/") {
        (StatusCode::OK, "application/json", orders)
    } else {
        (StatusCode::OK, "text/html; charset=utf-8", page)
    };
    let mut response = Response::new(Full::new(body));
    *response.status_mut() = status;
    for (name, value) in [
        ("content-type", media_type),
        ("cache-control", "no-store"),
        ("etag", "\"5f3759df\""),
        ("strict-transport-security", "max-age=31536000"),
        ("x-content-type-options", "nosniff"),
        ("vary", "accept-encoding"),
        ("set-cookie", "seen=1; path=/; httponly"),
    ] {
        response
            .headers_mut()
            .insert(name, hyper::header::HeaderValue::from_static(value));
    }
    Ok(response)
}

/// An order of `lines` lines, about 160 bytes each.
fn order(lines: usize) -> String {
    let line = "{\"sku\":\"AB-1001\",\"title\":\"Wool socks, three pairs\",\"quantity\":2,\"unit_price\":{\"amount\":129.0,\"currency\":\"NOK\"},\"warehouse\":\"north\",\"gift\":false}";
    format!(
        "{{\"id\":1001,\"customer\":10001,\"lines\":[{}]}}",
        vec![line; lines].join(",")
    )
}

/// Reads the whole journal with a tailer that writes `outputs`.
fn tail(tailer: &str, dir: &Path, name: &str, outputs: &str, journaled: usize) -> Result<(), Problem> {
    let begun = Instant::now();
    let settings = format!("journal_dir: journals\ncheckpoint_dir: checkpoints-{name}\n{outputs}");
    let file = format!("{name}.yaml");
    std::fs::write(dir.join(&file), settings)?;
    let mut command = Command::new(tailer);
    command.current_dir(dir).env("TAILER_CONFIG", &file);
    let mut running = Running(command.stdout(Stdio::piped()).spawn()?);
    let lines = BufReader::new(running.0.stdout.take().ok_or("no output")?).lines();
    let (found, all_found) = std::sync::mpsc::channel();
    // On a thread of its own, as a tailer that goes on without a line would hold this one up
    std::thread::spawn(move || {
        let read = lines.take(journaled).map_while(Result::ok).count();
        let _ = found.send(read);
    });
    match all_found.recv_timeout(PATIENCE) {
        Ok(read) if read == journaled => {}
        Ok(read) => return Err(format!("the tailer ended after {read} of {journaled} exchanges").into()),
        Err(_) => return Err(format!("the tailer did not find {journaled} exchanges in {PATIENCE:?}").into()),
    }
    println!("{journaled} exchanges in {:?}: {name}", begun.elapsed());
    stop(running)
}

/// Asks it to stop, which it must do as asked: a killed process writes no profile.
fn stop(mut running: Running) -> Result<(), Problem> {
    kill_process(Pid::from_child(&running.0), Signal::TERM)?;
    let status = running.0.wait()?;
    if status.code() != Some(143) {
        return Err(format!("ended with {status}").into());
    }
    Ok(())
}
