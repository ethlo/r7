//! `r7 --validate-only`: Java's `ConfigCheck`. Loads and validates server.yaml and routes.yaml as
//! startup does, builds the routes, and stops there: no listener, journal or upstream.

use std::path::{Path, PathBuf};

use r7_config::ConfigError;
use r7_config::server::{self, Environment};

use crate::build;

/// The variable that names the routes file, and the file when it names none.
pub const ROUTES_VARIABLE: &str = "R7_ROUTES_CONFIG";
const DEFAULT_ROUTES_FILE: &str = "routes.yaml";
/// The variable that names the server settings file, and the file when it names none.
pub const SERVER_VARIABLE: &str = "R7_SERVER_CONFIG";
const DEFAULT_SERVER_FILE: &str = "server.yaml";

/// The exit status of a valid configuration, and of one that is not.
pub const VALID: i32 = 0;
pub const INVALID: i32 = 1;

/// What a check prints, and its exit status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub status: i32,
    pub out: String,
    pub err: String,
}

/// Java's `ConfigCheck.run`. `files` supplies only the variables that name the files; `env`
/// resolves everything else (`${VAR}`, the environment-backed server defaults), as at startup.
pub fn run(files: &dyn Fn(&str) -> Option<String>, env: Environment) -> Outcome {
    let routes = PathBuf::from(files(ROUTES_VARIABLE).unwrap_or_else(|| DEFAULT_ROUTES_FILE.to_owned()));
    let mut checking: Option<String> = None;
    let result = (|| -> Result<String, Failure> {
        let server = server_file(files(SERVER_VARIABLE))?;
        require_routes_file(&routes)?;
        let server_exists = server.exists();
        checking = Some(if server_exists {
            server.display().to_string()
        } else {
            format!("built-in server defaults (no {})", server.display())
        });
        let server_text = if server_exists { Some(read(&server)?) } else { None };
        server::load(&server, server_text.as_deref(), env).map_err(Failure::Config)?;
        checking = Some(routes.display().to_string());
        build::build_from(&routes, &read(&routes)?, env).map_err(Failure::Config)?;
        Ok(if server_exists {
            format!("{} and {} OK", routes.display(), server.display())
        } else {
            format!(
                "{} OK, with the built-in server defaults (no {})",
                routes.display(),
                server.display()
            )
        })
    })();
    match result {
        Ok(line) => Outcome {
            status: VALID,
            out: format!("{line}\n"),
            err: String::new(),
        },
        Err(failure) => {
            // Problems in a file name it, with their line, on every line; any other (no routes
            // file, the built-in defaults refused) says what was being checked first
            let message = match failure {
                Failure::Config(e) if e.file.is_some() => e.to_string(),
                Failure::Config(e) => format!("{}{e}", prefix(checking.as_deref())),
                Failure::Message(m) => format!("{}{m}", prefix(checking.as_deref())),
            };
            Outcome {
                status: INVALID,
                out: String::new(),
                err: format!("{message}\n"),
            }
        }
    }
}

enum Failure {
    Config(ConfigError),
    Message(String),
}

fn prefix(checking: Option<&str>) -> String {
    checking.map_or_else(String::new, |c| format!("{c}: "))
}

/// Java's `BlockingGateway.serverFile`: server.yaml unless the variable names another, which must
/// then exist, since falling back to the defaults would drop an operator's limits unseen.
fn server_file(configured: Option<String>) -> Result<PathBuf, Failure> {
    let Some(configured) = configured.filter(|c| !r7_config::validation::is_blank(c)) else {
        return Ok(PathBuf::from(DEFAULT_SERVER_FILE));
    };
    let path = PathBuf::from(r7_config::validation::java_strip(&configured));
    if !path.is_file() {
        return Err(Failure::Message(format!(
            "{SERVER_VARIABLE} names {}, which is not a file. Create it, or leave {SERVER_VARIABLE} unset to run on the built-in server defaults.",
            absolute(&path)
        )));
    }
    Ok(path)
}

/// Java's `BlockingGateway.requireRoutesFile`.
fn require_routes_file(routes: &Path) -> Result<(), Failure> {
    if routes.is_file() {
        return Ok(());
    }
    Err(Failure::Message(format!(
        "No routes file at {}. r7 needs a routes.yaml: create one there, or set {ROUTES_VARIABLE} to where yours is.",
        absolute(routes)
    )))
}

fn read(file: &Path) -> Result<String, Failure> {
    let bytes = std::fs::read(file).map_err(|e| Failure::Message(format!("cannot read {}: {e}", file.display())))?;
    decode(file, bytes).map_err(Failure::Config)
}

/// Java's `ConfigurationManager.decode`: strict UTF-8, a malformed file refused as a problem in
/// it rather than read with replacement characters.
pub fn decode(file: &Path, bytes: Vec<u8>) -> Result<String, ConfigError> {
    String::from_utf8(bytes).map_err(|_| {
        ConfigError::new(vec![r7_config::ConfigProblem::new(None, "is not valid UTF-8")]).in_file(file, |_| None)
    })
}

fn absolute(path: &Path) -> String {
    std::path::absolute(path)
        .unwrap_or_else(|_| path.to_owned())
        .display()
        .to_string()
}
