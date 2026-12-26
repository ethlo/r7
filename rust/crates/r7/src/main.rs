//! The r7 gateway. So far it only checks a configuration (`--validate-only`); the gateway itself
//! comes with the data plane.

use std::process::ExitCode;

use r7_core::check;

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
    if !args.is_empty() {
        eprintln!("Unknown arguments: {}", args.join(" "));
    }
    eprintln!("Usage: r7 [{VALIDATE_ONLY}]");
    eprintln!(
        "  {VALIDATE_ONLY}  load and validate routes.yaml and server.yaml as at startup, then exit: 0 if valid, 1 if not"
    );
    if args.is_empty() {
        eprintln!("This Rust build does not run the gateway yet: only {VALIDATE_ONLY} is available.");
    }
    ExitCode::from(USAGE_ERROR)
}
