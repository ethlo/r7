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

/// Installs `extensions`, once in a process; later ones must name the same.
fn install(extensions: Extensions) -> Result<(), String> {
    static INSTALLED: OnceLock<Result<Vec<&'static str>, String>> = OnceLock::new();
    let names = names(&extensions);
    let installed = INSTALLED.get_or_init(|| extensions.install().map(|()| names.clone()));
    match installed {
        Ok(first) if *first == names => Ok(()),
        Ok(first) => Err(format!(
            "this test binary registered {first:?} already, and a process knows one set of filters \
             and predicates: register {names:?} in every TestGateway of it, or test them in another file under tests/"
        )),
        Err(message) => Err(message.clone()),
    }
}

fn names(extensions: &Extensions) -> Vec<&'static str> {
    let filters = extensions.filters.iter().map(|f| f.name);
    let mut names: Vec<_> = filters.chain(extensions.predicates.iter().map(|p| p.name)).collect();
    names.sort_unstable();
    names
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
            let length = text
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let mut body = vec![0; length];
            if stream.read_exact(&mut body).is_err() {
                return;
            }
            let answer = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
                head.len()
            );
            if stream
                .write_all(answer.as_bytes())
                .and_then(|()| stream.write_all(&head))
                .is_err()
            {
                return;
            }
            head.clear();
        }
    }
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
