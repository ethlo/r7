//! The r7 gateway, to build with filters and predicates of your own: implement [`Filter`] or
//! [`Predicate`], register it on a [`Gateway`] and run that. The name then works in routes.yaml
//! like a built-in one.
//!
//! ```no_run
//! use r7::{Answer, ClientRequest, Filter, Gateway};
//!
//! struct BlockToken(Settings);
//!
//! #[derive(serde::Deserialize)]
//! struct Settings {
//!     token_header: String,
//!     blocked_token: String,
//! }
//!
//! impl Filter for BlockToken {
//!     const NAME: &'static str = "BlockToken";
//!     type Config = Settings;
//!
//!     fn new(settings: Settings) -> Result<Self, String> {
//!         Ok(Self(settings))
//!     }
//!
//!     async fn on_client_request(&self, exchange: &mut ClientRequest<'_>) -> Result<(), Answer> {
//!         match exchange.request().header(&self.0.token_header) {
//!             Some(token) if token == self.0.blocked_token => Err(Answer::text(403, "Access Denied")),
//!             _ => Ok(()),
//!         }
//!     }
//! }
//!
//! fn main() -> std::process::ExitCode {
//!     Gateway::new().filter::<BlockToken>().run()
//! }
//! ```
//!
//! A plug-in crate is built into the published image by the builder image, without this
//! program's `main`: see [the plug-in guide](https://r7.ethlo.com/extensibility/).
#![warn(missing_docs)]

use std::process::ExitCode;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

pub use http;
use r7_core::check;
use r7_core::extensions::Extensions;
use r7_server::extension;
#[doc(inline)]
pub use r7_server::extension::{
    Answer, ClientRequest, ClientResponse, Completed, ComponentStatus, DeclarationLevel, Filter, Health, Predicate,
    Request, Response, ResponsePredicate, UpstreamOutcome, UpstreamRequest,
};
use r7_server::management::{self, Management};
use r7_server::reload;
use r7_server::report::Fixed;
use r7_server::runtime::{Runtime, Shared};
use tokio::signal::unix::{SignalKind, signal};
/// What a plug-in logs with: `r7::tracing::warn!("…")`. `R7_LOG` sets the levels.
pub use tracing;

#[cfg(feature = "testing")]
pub mod testing;

/// The allocator r7 is measured with, for the `#[global_allocator]` of a program that runs a
/// [`Gateway`].
pub use mimalloc::MiMalloc as Allocator;

const TAIL: &str = "tail";
const VALIDATE_ONLY: &str = "--validate-only";
const USAGE: &str = "\
Usage: r7 [tail] [--validate-only]
  Runs the gateway, by routes.yaml and server.yaml.
  tail             run the tailer instead, by tailer.yaml: it turns the gateway's journal into WARC files and JSON lines
  --validate-only  load and validate the files as at startup, then exit: 0 if valid, 1 if not
";
/// Java's `R7Helidon.USAGE_ERROR`: arguments this does not understand.
const USAGE_ERROR: u8 = 2;

/// The gateway program, and what it was built with beside r7's own filters and predicates.
#[derive(Default)]
pub struct Gateway {
    extensions: Extensions,
}

impl Gateway {
    /// r7 with its own filters and predicates, and nothing else yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes the filter's `NAME` known to routes.yaml.
    pub fn filter<F: Filter>(&mut self) -> &mut Self {
        extension::filter::<F>(&mut self.extensions);
        self
    }

    /// Makes the predicate's `NAME` known to routes.yaml, for a route's `match`.
    pub fn predicate<P: Predicate>(&mut self) -> &mut Self {
        extension::predicate::<P>(&mut self.extensions);
        self
    }

    /// Makes the predicate's `NAME` known to the journal's `on_response` rules.
    pub fn response_predicate<P: ResponsePredicate>(&mut self) -> &mut Self {
        extension::response_predicate::<P>(&mut self.extensions);
        self
    }

    /// The whole program, for `main` to return: without arguments it serves until it is stopped,
    /// with `tail` it is the tailer, which has no use for what is registered here, and
    /// `--validate-only` checks the configuration of either and exits. Once in a process.
    pub fn run(&mut self) -> ExitCode {
        // Lossy, as Java decodes them: an argument that is not UTF-8 still gets the usage text
        let args: Vec<String> = std::env::args_os()
            .skip(1)
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        // Lossy, as Java decodes the environment: a file named by a value that is not UTF-8 is
        // then not found and refused, never taken for an unset variable
        let env = |name: &str| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned());
        let _flush = r7_config::logging::FlushAtEnd;
        match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            [] => self.installed(serve),
            [VALIDATE_ONLY] => self.installed(|| {
                // In the order `serve` finds them
                if let Err(message) = r7_config::logging::check(&env).and_then(|()| r7_server::tls::trust_named(&env)) {
                    return failed(&message);
                }
                let outcome = check::run_and(&env, &env, |loaded| Runtime::check(&loaded.server, &loaded.snapshot));
                print!("{}", outcome.out);
                eprint!("{}", outcome.err);
                ExitCode::from(u8::try_from(outcome.status).unwrap_or(1))
            }),
            [TAIL] => match r7_tailer::app::main(&env) {
                Ok(signal) => ExitCode::from(u8::try_from(128 + signal).unwrap_or(1)),
                Err(message) => failed(&message),
            },
            [TAIL, VALIDATE_ONLY] => {
                let checked = r7_config::logging::check(&env)
                    .and_then(|()| r7_config::tailer::check(&env).map_err(|e| e.to_string()));
                match checked {
                    Ok(checked) => {
                        println!("{checked}");
                        ExitCode::SUCCESS
                    }
                    Err(message) => failed(&message),
                }
            }
            _ => {
                eprint!("Unknown arguments: {}\n{USAGE}", args.join(" "));
                ExitCode::from(USAGE_ERROR)
            }
        }
    }

    fn installed(&mut self, then: impl FnOnce() -> ExitCode) -> ExitCode {
        match std::mem::take(&mut self.extensions).install() {
            Ok(()) => then(),
            Err(message) => failed(&message),
        }
    }
}

fn failed(message: &str) -> ExitCode {
    r7_config::logging::say(message);
    ExitCode::from(1)
}

/// Loads the configuration as Java's `BlockingGateway.fromEnvironment` does and serves until
/// the process is stopped; 1 when the configuration is refused or the port cannot be had.
fn serve() -> ExitCode {
    let started = SystemTime::now();
    let env = |name: &str| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned());
    if let Err(message) = r7_config::logging::start(&env).and_then(|()| r7_server::tls::trust_named(&env)) {
        return failed(&message);
    }
    let loaded = match check::load(&env, &env) {
        Ok(loaded) => loaded,
        Err(message) => {
            return failed(&message);
        }
    };
    // One worker per core this process may run on (its cpuset or affinity, not the host's)
    let workers = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    r7_server::workers::configure(workers);
    let shared = match Shared::open(&loaded.server, &env) {
        Ok(shared) => shared,
        Err(message) => {
            return failed(&message);
        }
    };
    let runtime = match Runtime::new(&loaded.server, &loaded.snapshot, shared.clone()) {
        Ok(runtime) => runtime,
        Err(message) => {
            return failed(&message);
        }
    };
    let core = loaded.server.server();
    let address = format!("{}:{}", core.host(), core.port());
    let mut listeners = match r7_server::server::bind(&address, workers, core.backlog()) {
        Ok(listeners) => listeners,
        Err(e) => {
            return failed(&format!("cannot listen on {address}: {e}"));
        }
    };
    let gateway = reload::Gateway::new(runtime);
    let port = loaded.server.management();
    let management_address = format!("{}:{}", port.host(&env), port.port());
    let bound = r7_server::server::bind(&management_address, 1, 1024).map(|mut l| l.remove(0));
    let management_listener = match bound {
        Ok(listener) => listener,
        Err(e) => {
            return failed(&format!("cannot listen on {management_address}: {e}"));
        }
    };
    let fixed = Fixed::new(
        &loaded.server,
        loaded.server_file.as_deref(),
        &loaded.routes_file,
        started,
        &env,
    );
    let management = match Management::new(gateway.clone(), &loaded.server, fixed, &env) {
        Ok(management) => Arc::new(management),
        Err(message) => {
            return failed(&message);
        }
    };
    let first = listeners.remove(0);
    // Worker 0 is this thread, and it also waits for the signal to stop
    let others = Arc::new(Mutex::new(Vec::new()));
    let server = loaded.server.clone();
    // Kept until the journal is closed: it holds the lock on the journal's directory
    let held = shared.clone();
    let signalled = Arc::new(AtomicU8::new(0));
    let signal = signalled.clone();
    let workers = others.clone();
    let retention = shared.journaling.as_ref().map(|j| j.retention.clone());
    let also = move |gateway: &Arc<reload::Gateway>| {
        // Before anything is served: a signal that nobody waits for ends the process at once,
        // with exchanges open and the journal unsealed
        stop_on_signals(gateway, &signal)?;
        let threads = || workers.lock().unwrap_or_else(|e| e.into_inner());
        // Not on a worker, so that nothing it does holds a request up, nor the other way round
        let background = move |gateway: &Arc<reload::Gateway>| {
            gateway.current().start_health_checks();
            tokio::spawn(shared.metrics.clone().run());
            let env: reload::Env =
                Arc::new(|name: &str| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned()));
            drop(reload::watch(
                gateway.clone(),
                loaded.routes_file,
                reload::Loaded {
                    modified: loaded.routes_modified,
                    content: &loaded.routes_bytes,
                },
                reload::builder(server, env, shared),
            ));
        };
        threads().push(management::start(management, management_listener, background)?);
        if let Some(retention) = retention {
            // Not waited for: a segment it did not get to is there for the next start
            std::thread::Builder::new()
                .name("r7-retention".to_owned())
                .spawn(move || retention.run())
                .map_err(|e| format!("cannot start a thread: {e}"))?;
        }
        for (index, listener) in listeners.into_iter().enumerate() {
            let thread = spawn_worker(index + 1, listener, gateway.clone())?;
            threads().push(thread);
        }
        tracing::info!("r7 gateway listening on {address}, management on {management_address}");
        Ok(())
    };
    if let Err(message) = worker(0, first, gateway, also) {
        return failed(&message);
    }
    let others = std::mem::take(&mut *others.lock().unwrap_or_else(|e| e.into_inner()));
    for thread in others {
        let _ = thread.join();
    }
    // Every worker is gone, and with it every exchange: nothing is counted or written after this
    if let Err(e) = held.metrics.save() {
        tracing::error!("could not save the route metrics: {e}");
    }
    if let Some(Err(e)) = held.journaling.map(|j| j.journal.close()) {
        tracing::error!("the journal was not closed cleanly, and is recovered at the next start: {e}");
    }
    ExitCode::from(128 + signalled.load(Ordering::Relaxed))
}

/// Stops the gateway on SIGTERM or SIGINT, and says which it was in `signalled`: the exit status
/// is then 128 more, as a shell's and Java's is.
fn stop_on_signals(gateway: &Arc<reload::Gateway>, signalled: &Arc<AtomicU8>) -> Result<(), String> {
    for kind in [SignalKind::terminate(), SignalKind::interrupt()] {
        let mut signals = signal(kind).map_err(|e| format!("cannot listen for signals: {e}"))?;
        let (gateway, signalled) = (gateway.clone(), signalled.clone());
        tokio::spawn(async move {
            signals.recv().await;
            let number = u8::try_from(kind.as_raw_value()).unwrap_or(0);
            let _ = signalled.compare_exchange(0, number, Ordering::Relaxed, Ordering::Relaxed);
            gateway.stop();
        });
    }
    Ok(())
}

/// A worker on a thread of its own; the gateway does not go on without one of them.
fn spawn_worker(
    index: usize,
    listener: std::net::TcpListener,
    gateway: Arc<reload::Gateway>,
) -> Result<std::thread::JoinHandle<()>, String> {
    std::thread::Builder::new()
        .name(format!("r7-worker-{index}"))
        .spawn(move || {
            if let Err(message) = worker(index, listener, gateway, |_| Ok(())) {
                r7_config::logging::say(&message);
                std::process::exit(1);
            }
        })
        .map_err(|e| format!("cannot start a worker: {e}"))
}

/// One worker: a single-threaded runtime serving `listener` until the gateway stops or it fails;
/// `also` starts more on it first.
fn worker(
    index: usize,
    listener: std::net::TcpListener,
    gateway: Arc<reload::Gateway>,
    also: impl FnOnce(&Arc<reload::Gateway>) -> Result<(), String>,
) -> Result<(), String> {
    r7_server::workers::enter(index);
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the runtime: {e}"))?;
    let served = tokio.block_on(async move {
        let listener = tokio::net::TcpListener::from_std(listener).map_err(|e| format!("the listener failed: {e}"))?;
        also(&gateway)?;
        r7_server::server::serve_gateway(listener, gateway)
            .await
            .map_err(|e| format!("the listener failed: {e}"))
    });
    // Ends the exchanges still open, which records them, but does not wait for blocking work: a
    // password check or a file system that hangs would keep the journal from being sealed
    tokio.shutdown_background();
    served
}
