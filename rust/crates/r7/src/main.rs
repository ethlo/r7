//! The r7 gateway. Without arguments it runs the data plane; `--validate-only` checks a
//! configuration and exits. The journal and the management listener come in later milestones.

use std::process::ExitCode;
use std::sync::Arc;

use r7_core::check;
use r7_server::runtime::Runtime;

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
    let runtime = match Runtime::new(&loaded.server, &loaded.snapshot) {
        Ok(runtime) => runtime,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(1);
        }
    };
    let core = loaded.server.server();
    let address = format!("{}:{}", core.host(), core.port());
    let tokio = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(tokio) => tokio,
        Err(e) => {
            eprintln!("cannot start the runtime: {e}");
            return ExitCode::from(1);
        }
    };
    tokio.block_on(async move {
        let listener = match tokio::net::TcpListener::bind(&address).await {
            Ok(listener) => listener,
            Err(e) => {
                eprintln!("cannot listen on {address}: {e}");
                return ExitCode::from(1);
            }
        };
        eprintln!("r7 gateway listening on {address}");
        let gateway = r7_server::reload::Gateway::new(runtime);
        let env: r7_server::reload::Env =
            Arc::new(|name: &str| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned()));
        let routes = r7_core::check::routes_file(&|name| env(name));
        let _reload = r7_server::reload::watch(
            gateway.clone(),
            routes,
            r7_server::reload::builder(loaded.server.clone(), env),
        );
        match r7_server::server::serve_gateway(listener, gateway).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("the listener failed: {e}");
                ExitCode::from(1)
            }
        }
    })
}
