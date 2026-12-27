//! The r7 gateway. Without arguments it runs the data plane; `--validate-only` checks a
//! configuration and exits. The journal and the management listener come in later milestones.

use std::process::ExitCode;
use std::sync::Arc;

use r7_core::check;
use r7_server::recording::Journaling;
use r7_server::reload::Gateway;
use r7_server::runtime::Runtime;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

const VALIDATE_ONLY: &str = "--validate-only";
/// Java's `R7Helidon.USAGE_ERROR`: arguments this does not understand.
const USAGE_ERROR: u8 = 2;

fn main() -> ExitCode {
    // Lossy, as Java decodes them: an argument that is not UTF-8 still gets the usage text
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if args.len() == 1 && args[0] == VALIDATE_ONLY {
        // Lossy, as Java decodes the environment: a file named by a value that is not UTF-8 is
        // then not found and refused, never taken for an unset variable
        let env = |name: &str| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned());
        let outcome = check::run(&env, &env);
        print!("{}", outcome.out);
        eprint!("{}", outcome.err);
        return ExitCode::from(u8::try_from(outcome.status).unwrap_or(1));
    }
    if args.is_empty() {
        return run();
    }
    eprintln!("Unknown arguments: {}", args.join(" "));
    eprintln!("Usage: r7 [{VALIDATE_ONLY}]");
    eprintln!(
        "  {VALIDATE_ONLY}  load and validate routes.yaml and server.yaml as at startup, then exit: 0 if valid, 1 if not"
    );
    ExitCode::from(USAGE_ERROR)
}

/// Loads the configuration as Java's `BlockingGateway.fromEnvironment` does and serves until
/// the process is stopped; 1 when the configuration is refused or the port cannot be had.
fn run() -> ExitCode {
    let env = |name: &str| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned());
    let loaded = match check::load(&env, &env) {
        Ok(loaded) => loaded,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(1);
        }
    };
    // One worker per core this process may run on (its cpuset or affinity, not the host's)
    let workers = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    r7_server::workers::configure(workers);
    let journaling = match Journaling::open(&loaded.server, &env) {
        Ok(journaling) => journaling,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(1);
        }
    };
    let runtime = match Runtime::new(&loaded.server, &loaded.snapshot, Some(journaling.clone())) {
        Ok(runtime) => runtime,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(1);
        }
    };
    let core = loaded.server.server();
    let address = format!("{}:{}", core.host(), core.port());
    let mut listeners = match r7_server::server::bind(&address, workers) {
        Ok(listeners) => listeners,
        Err(e) => {
            eprintln!("cannot listen on {address}: {e}");
            return ExitCode::from(1);
        }
    };
    eprintln!("r7 gateway listening on {address}");
    let gateway = Gateway::new(runtime);
    let first = listeners.remove(0);
    for (index, listener) in listeners.into_iter().enumerate() {
        let gateway = gateway.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("r7-worker-{}", index + 1))
            .spawn(move || {
                if let Err(message) = worker(index + 1, listener, gateway, |_| {}) {
                    eprintln!("{message}");
                    std::process::exit(1);
                }
            });
        if let Err(e) = spawned {
            eprintln!("cannot start a worker: {e}");
            return ExitCode::from(1);
        }
    }
    // Worker 0 is this thread, and it also watches routes.yaml
    let server = loaded.server.clone();
    let (routes_modified, routes_bytes) = (loaded.routes_modified, loaded.routes_bytes);
    let reloads = move |gateway: &Arc<Gateway>| {
        let env: r7_server::reload::Env =
            Arc::new(|name: &str| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned()));
        let routes = r7_core::check::routes_file(&|name| env(name));
        drop(r7_server::reload::watch(
            gateway.clone(),
            routes,
            r7_server::reload::Loaded {
                modified: routes_modified,
                content: &routes_bytes,
            },
            r7_server::reload::builder(server, env, Some(journaling)),
        ));
    };
    match worker(0, first, gateway, reloads) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(1)
        }
    }
}

/// One worker: a single-threaded runtime serving `listener` until it fails; `also` starts more
/// on it first.
fn worker(
    index: usize,
    listener: std::net::TcpListener,
    gateway: Arc<Gateway>,
    also: impl FnOnce(&Arc<Gateway>),
) -> Result<(), String> {
    r7_server::workers::enter(index);
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the runtime: {e}"))?;
    tokio.block_on(async move {
        let listener = tokio::net::TcpListener::from_std(listener).map_err(|e| format!("the listener failed: {e}"))?;
        also(&gateway);
        r7_server::server::serve_gateway(listener, gateway)
            .await
            .map_err(|e| format!("the listener failed: {e}"))
    })
}
