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

/// A configuration as startup loads it.
pub struct Loaded {
    pub server: server::ServerConfig,
    /// The server.yaml that was read, if there was one
    pub server_file: Option<PathBuf>,
    pub snapshot: build::Snapshot,
    pub routes_file: PathBuf,
    /// routes.yaml as read, and its time as seen just before: what a reload compares against
    pub routes_bytes: Vec<u8>,
    pub routes_modified: Option<std::time::SystemTime>,
}

/// Loads server.yaml and routes.yaml as startup does: `Err` with what `--validate-only` would
/// print. `files` supplies only the variables that name the files; `env` resolves everything
/// else (`${VAR}`, the environment-backed server defaults).
pub fn load(files: &dyn Fn(&str) -> Option<String>, env: Environment) -> Result<Loaded, String> {
    let mut checking: Option<String> = None;
    attempt(files, env, &mut checking)
        .map(|(_, loaded)| loaded)
        .map_err(|failure| message(failure, checking.as_deref()))
}

/// Java's `ConfigCheck.run`. `files` supplies only the variables that name the files; `env`
/// resolves everything else (`${VAR}`, the environment-backed server defaults), as at startup.
pub fn run(files: &dyn Fn(&str) -> Option<String>, env: Environment) -> Outcome {
    let mut checking: Option<String> = None;
    match attempt(files, env, &mut checking) {
        Ok((line, _)) => Outcome {
            status: VALID,
            out: format!("{line}\n"),
            err: String::new(),
        },
        Err(failure) => Outcome {
            status: INVALID,
            out: String::new(),
            err: format!("{}\n", message(failure, checking.as_deref())),
        },
    }
}

/// Problems in a file name it, with their line, on every line; any other (no routes file, the
/// built-in defaults refused) says what was being checked first.
fn message(failure: Failure, checking: Option<&str>) -> String {
    match failure {
        Failure::Config(e) if e.file.is_some() => e.to_string(),
        Failure::Config(e) => format!("{}{e}", prefix(checking)),
        Failure::Message(m) => format!("{}{m}", prefix(checking)),
    }
}

fn attempt(
    files: &dyn Fn(&str) -> Option<String>,
    env: Environment,
    checking: &mut Option<String>,
) -> Result<(String, Loaded), Failure> {
    let routes = routes_file(files);
    let server = server_file(files(SERVER_VARIABLE))?;
    require_routes_file(&routes)?;
    let server_exists = server.exists();
    *checking = Some(if server_exists {
        server.display().to_string()
    } else {
        format!("built-in server defaults (no {})", server.display())
    });
    let server_text = if server_exists { Some(read(&server)?) } else { None };
    let config = server::load(&server, server_text.as_deref(), env).map_err(Failure::Config)?;
    *checking = Some(routes.display().to_string());
    let routes_modified = std::fs::metadata(&routes).and_then(|m| m.modified()).ok();
    let routes_bytes = read_bytes(&routes)?;
    let routes_text = decode(&routes, routes_bytes.clone()).map_err(Failure::Config)?;
    let snapshot = build::build_from(&routes, &routes_text, env).map_err(Failure::Config)?;
    let line = if server_exists {
        format!("{} and {} OK", routes.display(), server.display())
    } else {
        format!(
            "{} OK, with the built-in server defaults (no {})",
            routes.display(),
            server.display()
        )
    };
    Ok((
        line,
        Loaded {
            server: config,
            server_file: server_exists.then_some(server),
            routes_file: routes,
            snapshot,
            routes_bytes,
            routes_modified,
        },
    ))
}

/// The routes file: the one the variable names, else routes.yaml in the working directory.
pub fn routes_file(files: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    PathBuf::from(files(ROUTES_VARIABLE).unwrap_or_else(|| DEFAULT_ROUTES_FILE.to_owned()))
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
    decode(file, read_bytes(file)?).map_err(Failure::Config)
}

fn read_bytes(file: &Path) -> Result<Vec<u8>, Failure> {
    std::fs::read(file).map_err(|e| Failure::Message(format!("cannot read {}: {e}", file.display())))
}

/// Java's `ConfigurationManager.decode`: see [`r7_config::yaml::decode`].
pub fn decode(file: &Path, bytes: Vec<u8>) -> Result<String, ConfigError> {
    r7_config::yaml::decode(file, bytes)
}

fn absolute(path: &Path) -> String {
    std::path::absolute(path)
        .unwrap_or_else(|_| path.to_owned())
        .display()
        .to_string()
}
