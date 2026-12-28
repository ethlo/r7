//! Tests for a plug-in, against the real gateway: `r7 = { git = "…", features = ["testing"] }`
//! under `[dev-dependencies]`.
//!
//! [`TestGateway`] runs the gateway in the test's process with the plug-in registered and a
//! `routes.yaml` given as text, and sends it requests over HTTP. A test checks what a client
//! gets, through the same pipeline as production: the checks before routing, the order of the
//! filters, `HEAD`, and the refusal of a bad setting with its line.
//!
//! ```no_run
//! # use r7::{Answer, ClientRequest, Filter};
//! # struct Hello;
//! # impl Filter for Hello {
//! #     const NAME: &'static str = "Hello";
//! #     type Config = std::collections::BTreeMap<String, String>;
//! #     fn new(_: Self::Config) -> Result<Self, String> { Ok(Self) }
//! #     async fn on_client_request(&self, _: &mut ClientRequest<'_>) -> Result<(), Answer> {
//! #         Err(Answer::text(200, "hello"))
//! #     }
//! # }
//! use r7::testing::TestGateway;
//!
//! #[test]
//! fn it_says_hello() {
//!     let gateway = TestGateway::new()
//!         .filter::<Hello>()
//!         .start("routes:\n  - id: hello\n    match:\n      - PathPrefix:\n          prefix: /\n    filters:\n      - Hello:\n")
//!         .expect("routes.yaml");
//!     let answer = gateway.get("/");
//!     assert_eq!(answer.status(), 200);
//!     assert_eq!(answer.body(), b"hello");
//! }
//! ```
//!
//! The filters and predicates a process knows are set once, as in the gateway itself: every
//! `TestGateway` of one test binary registers the same ones.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1::handshake;
use hyper_util::rt::TokioIo;
use r7_core::extensions::Extensions;
use r7_server::extension;
use r7_server::recording::Journaling;
use r7_server::reload;
use r7_server::runtime::{Runtime, Shared};

use crate::{Filter, Predicate, ResponsePredicate};

/// The fingerprint key of every test gateway: tests need one, and none of them a secret.
const FINGERPRINT_KEY: &str = "only-for-tests-of-r7-plug-ins-and-long-enough";
/// How long a request may take before the test fails on it.
const PATIENCE: Duration = Duration::from_secs(30);

/// The filters and predicates a [`RunningGateway`] knows, beside r7's own.
#[derive(Default)]
pub struct TestGateway {
    extensions: Extensions,
}

impl TestGateway {
    /// r7 with its own filters and predicates, and nothing else yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// As [`Gateway::filter`](crate::Gateway::filter).
    pub fn filter<F: Filter>(mut self) -> Self {
        extension::filter::<F>(&mut self.extensions);
        self
    }

    /// As [`Gateway::predicate`](crate::Gateway::predicate).
    pub fn predicate<P: Predicate>(mut self) -> Self {
        extension::predicate::<P>(&mut self.extensions);
        self
    }

    /// As [`Gateway::response_predicate`](crate::Gateway::response_predicate).
    pub fn response_predicate<P: ResponsePredicate>(mut self) -> Self {
        extension::response_predicate::<P>(&mut self.extensions);
        self
    }

    /// Builds `routes` as the gateway does at startup and serves them on a free port of
    /// `127.0.0.1`, with a journal in a directory of its own. Relative paths in `routes` start in
    /// the test's working directory, which is the crate's.
    ///
    /// # Errors
    /// What `--validate-only` would say of `routes`, each problem at its line, such as an `Err`
    /// from a filter's `new`. Also when another `TestGateway` of this process registered other
    /// filters or predicates.
    pub fn start(self, routes: &str) -> Result<RunningGateway, String> {
        install(self.extensions)?;
        let dir = scratch()?;
        let env = env();
        let server = format!(
            "storage:\n  work_dir: '{}'\n  shard_count: 1\n  pre_fault: false\n  shard_size: 64KB\n  compression: none\n",
            dir.display()
        );
        let started = (|| {
            let config =
                r7_config::server::load("server.yaml".as_ref(), Some(&server), &env).map_err(|e| e.to_string())?;
            let snapshot =
                r7_core::build::build_from("routes.yaml".as_ref(), routes, &env).map_err(|e| e.to_string())?;
            let journaling = Journaling::open(&config, &env)?;
            let shared = Shared {
                journaling: Some(journaling.clone()),
                ..Shared::default()
            };
            let gateway = reload::Gateway::new(Runtime::new(&config, &snapshot, shared)?);
            Ok::<_, String>((gateway, journaling))
        })();
        let (gateway, journaling) = match started {
            Ok(started) => started,
            Err(message) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(message);
            }
        };
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("cannot listen: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("cannot listen: {e}"))?;
        let address = listener.local_addr().map_err(|e| format!("cannot listen: {e}"))?;
        let served = gateway.clone();
        let serving = std::thread::Builder::new()
            .name("r7-test-gateway".to_owned())
            .spawn(move || {
                let tokio = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("a runtime for the test gateway");
                tokio.block_on(async move {
                    let listener = tokio::net::TcpListener::from_std(listener).expect("the listener registers");
                    if let Err(e) = r7_server::server::serve_gateway(listener, served).await {
                        tracing::error!("the test gateway stopped serving: {e}");
                    }
                });
            })
            .map_err(|e| format!("cannot start a thread: {e}"))?;
        Ok(RunningGateway {
            address,
            gateway,
            journaling,
            dir,
            serving: Some(serving),
        })
    }

    /// The address of an upstream for routes under test, as `http://127.0.0.1:<port>`: it
    /// answers every request with 200 and, as its `text/plain` body, the request head it got. A
    /// test sees in it what `on_upstream_request` changed.
    pub fn upstream() -> &'static str {
        static UPSTREAM: OnceLock<String> = OnceLock::new();
        UPSTREAM.get_or_init(|| {
            let listener = TcpListener::bind("127.0.0.1:0").expect("a port for the test upstream");
            let port = listener.local_addr().expect("bound").port();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    std::thread::spawn(move || echo(stream));
                }
            });
            format!("http://127.0.0.1:{port}")
        })
    }
}

/// A gateway serving the routes it was started with, until it is dropped.
pub struct RunningGateway {
    address: SocketAddr,
    gateway: Arc<reload::Gateway>,
    journaling: Arc<Journaling>,
    dir: PathBuf,
    serving: Option<std::thread::JoinHandle<()>>,
}

impl RunningGateway {
    /// Where it listens.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// A `GET` of `target`, a path with an optional query, with `Host: app.example.com`.
    ///
    /// # Panics
    /// When the gateway does not answer, which fails the test.
    pub fn get(&self, target: &str) -> http::Response<Vec<u8>> {
        let request = http::Request::get(target)
            .header("Host", "app.example.com")
            .body(Vec::new())
            .expect("a request");
        self.request(request)
    }

    /// Sends `request` on a connection of its own; its URI is the target, a path with an
    /// optional query. The body is sent with its length, and `Host: app.example.com` unless it
    /// has a `Host`.
    ///
    /// # Panics
    /// When the gateway does not answer, which fails the test.
    pub fn request(&self, mut request: http::Request<Vec<u8>>) -> http::Response<Vec<u8>> {
        if !request.headers().contains_key(http::header::HOST) {
            request
                .headers_mut()
                .insert(http::header::HOST, http::HeaderValue::from_static("app.example.com"));
        }
        let address = self.address;
        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime for the test client");
        tokio.block_on(async move {
            let exchange = async {
                let stream = tokio::net::TcpStream::connect(address).await?;
                let (mut sender, connection) = handshake(TokioIo::new(stream)).await?;
                tokio::spawn(connection);
                let (head, body) = request.into_parts();
                let response = sender
                    .send_request(http::Request::from_parts(head, Full::new(Bytes::from(body))))
                    .await?;
                let (head, body) = response.into_parts();
                let body = body.collect().await?.to_bytes().to_vec();
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(http::Response::from_parts(head, body))
            };
            match tokio::time::timeout(PATIENCE, exchange).await {
                Ok(Ok(response)) => response,
                Ok(Err(e)) => panic!("the test gateway did not answer: {e}"),
                Err(_) => panic!("the test gateway did not answer within {PATIENCE:?}"),
            }
        })
    }

    /// Stops the gateway and returns its journal as the tailer's JSON lines, one exchange each,
    /// in the order they were recorded. What a route journals follows its `journal` settings, as
    /// in production: give the route `journal: {request: {level: METADATA}, response: {level:
    /// METADATA}}` to have a line for each exchange. A line holds, among the rest,
    /// `"status":403`, the `"identity"` a filter set, and headers not on the journal's safe list
    /// as fingerprints (`"X-Api-Key":["fp:…"]`); the format is in the journaling guide.
    ///
    /// # Panics
    /// When the journal cannot be read, which fails the test.
    pub fn journal(mut self) -> Vec<String> {
        self.stop().expect("the journal closes");
        json_lines(&self.dir).expect("the journal is read")
    }

    fn stop(&mut self) -> std::io::Result<()> {
        let Some(serving) = self.serving.take() else {
            return Ok(());
        };
        self.gateway.stop();
        let _ = serving.join();
        self.journaling.journal.close()
    }
}

impl Drop for RunningGateway {
    fn drop(&mut self) {
        let _ = self.stop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Installs `extensions`, once in a process; later ones must be the same.
fn install(extensions: Extensions) -> Result<(), String> {
    static INSTALLED: OnceLock<Result<Vec<Registered>, String>> = OnceLock::new();
    let these = registered(&extensions);
    let installed = INSTALLED.get_or_init(|| extensions.install().map(|()| these.clone()));
    match installed {
        Ok(first) if *first == these => Ok(()),
        Ok(first) => Err(format!(
            "this test binary registered {} already, and a process knows one set of filters \
             and predicates: register {} in every TestGateway of it, or test them in another file under tests/",
            listed(first),
            listed(&these)
        )),
        Err(message) => Err(message.clone()),
    }
}

/// What a registration is: its kind, its name and the code that makes it, as two types of one
/// name are not the same.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Registered {
    kind: &'static str,
    name: &'static str,
    create: usize,
}

fn registered(extensions: &Extensions) -> Vec<Registered> {
    let filters = extensions.filters.iter().map(|f| Registered {
        kind: "filter",
        name: f.name,
        create: f.create as usize,
    });
    let predicates = extensions.predicates.iter().map(|p| Registered {
        kind: if p.response { "response predicate" } else { "predicate" },
        name: p.name,
        create: p.create as usize,
    });
    let mut all: Vec<_> = filters.chain(predicates).collect();
    all.sort_unstable();
    all
}

fn listed(registered: &[Registered]) -> String {
    let each: Vec<_> = registered
        .iter()
        .map(|r| format!("the {} {}", r.kind, r.name))
        .collect();
    format!("[{}]", each.join(", "))
}

/// The process's environment, with a fingerprint key.
fn env() -> impl Fn(&str) -> Option<String> {
    |name: &str| {
        if name == "R7_FINGERPRINT_KEY" {
            Some(FINGERPRINT_KEY.to_owned())
        } else {
            std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
        }
    }
}

/// A new, empty directory for one gateway's journal.
fn scratch() -> Result<PathBuf, String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "r7-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    Ok(dir)
}

/// Answers each request on `stream` with 200 and its head as the body.
fn echo(mut stream: std::net::TcpStream) {
    let mut head = Vec::new();
    let mut byte = [0];
    while matches!(stream.read(&mut byte), Ok(1)) {
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            // A body the request says it has is read and left out of the answer
            let text = String::from_utf8_lossy(&head).to_ascii_lowercase();
            let field = |name: &str| text.lines().find_map(|line| line.strip_prefix(name).map(str::trim));
            let read = if field("transfer-encoding:").is_some_and(|v| v.contains("chunked")) {
                skip_chunks(&mut stream)
            } else {
                let length = field("content-length:")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0);
                stream.read_exact(&mut vec![0; length])
            };
            if read.is_err() {
                return;
            }
            let answer = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
                head.len()
            );
            // The answer to HEAD has the length of the GET's body, and none
            let body: &[u8] = if text.starts_with("head ") { &[] } else { &head };
            if stream
                .write_all(answer.as_bytes())
                .and_then(|()| stream.write_all(body))
                .is_err()
            {
                return;
            }
            head.clear();
        }
    }
}

/// Reads a chunked body to its end, trailers too.
fn skip_chunks(stream: &mut std::net::TcpStream) -> std::io::Result<()> {
    loop {
        let size = crlf_line(stream)?;
        let size = size.split(';').next().unwrap_or_default().trim();
        let size =
            usize::from_str_radix(size, 16).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if size == 0 {
            // Trailers, up to the empty line
            while !crlf_line(stream)?.is_empty() {}
            return Ok(());
        }
        // The chunk and the CRLF after it
        stream.read_exact(&mut vec![0; size + 2])?;
    }
}

/// One line, without its CRLF.
fn crlf_line(stream: &mut std::net::TcpStream) -> std::io::Result<String> {
    let mut line = Vec::new();
    let mut byte = [0];
    while !line.ends_with(b"\r\n") {
        stream.read_exact(&mut byte)?;
        line.push(byte[0]);
    }
    line.truncate(line.len() - 2);
    Ok(String::from_utf8_lossy(&line).into_owned())
}

/// The JSON lines the tailer makes of the sealed journal in `dir`.
fn json_lines(dir: &Path) -> std::io::Result<Vec<String>> {
    let out = dir.join("json");
    let text = format!(
        "journal_dir: '{}'\ncheckpoint_dir: '{}'\nwarc:\n  enabled: false\njson:\n  output: file\n  output_dir: '{}'\n",
        dir.display(),
        dir.join("checkpoints").display(),
        out.display()
    );
    let env = env();
    let config = r7_config::tailer::load("tailer.yaml".as_ref(), Some(&text), &env)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let stop = r7_tailer::tailer::Stop::default();
    let outputs = r7_tailer::app::outputs(&config, &stop)?;
    let mut tailer = r7_tailer::tailer::Tailer::open(
        Path::new(config.journal_dir()),
        Path::new(config.checkpoint_dir()),
        outputs,
        r7_tailer::integrity::Logged,
        r7_tailer::reassembly::ReassemblyOptions::default(),
        stop,
    )?;
    // The journal is sealed: what one tick does not read, the next does, until nothing is new
    for _ in 0..4 {
        tailer.tick()?;
    }
    tailer.shutdown();
    tailer.listener_mut().close()?;
    let mut files: Vec<_> = std::fs::read_dir(&out)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<_>>()?;
    files.sort();
    let mut lines = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(file)?;
        lines.extend(text.lines().map(str::to_owned));
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    #[test]
    fn the_echo_upstream_reads_chunks_and_answers_head_without_a_body() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bound");
        let address = listener.local_addr().expect("there");
        std::thread::spawn(move || super::echo(listener.accept().expect("accepted").0));
        let mut client = std::net::TcpStream::connect(address).expect("connected");
        let chunked = "POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\nX-T: 1\r\n\r\n";
        let head = "HEAD / HTTP/1.1\r\nHost: a\r\n\r\n";
        client.write_all(format!("{chunked}{head}").as_bytes()).expect("sent");
        client.shutdown(std::net::Shutdown::Write).expect("shut");
        let mut answers = String::new();
        client.read_to_string(&mut answers).expect("read");
        // The POST's head echoed, then HEAD's answer with a length and no body
        assert_eq!(answers.matches("HTTP/1.1 200 OK").count(), 2, "two answers");
        let head_length = format!("Content-Length: {}\r\n\r\n", head.len());
        assert!(
            answers.ends_with(&head_length),
            "HEAD answered with a length and no body"
        );
        assert!(
            !answers.contains("abc"),
            "the chunked body is not answered as a request"
        );
    }
}
