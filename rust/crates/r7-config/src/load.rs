//! Reads one configuration file: parsed, its variables filled in, bound and validated.

use std::io;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;

use crate::bind::bind;
use crate::problem::{ConfigError, ConfigProblem};
use crate::source::{Source, interpolate_document};
use crate::validation::{is_blank, java_strip};
use crate::yaml::{Node, decode, parse};

/// Variables the process reads, as a function so a caller can hold them fixed.
pub type Environment<'a> = &'a dyn Fn(&str) -> Option<String>;

/// The settings in `text`, read from `file`, or the defaults when it is `None` (no file). An error
/// holds every problem, each at its line.
pub fn load<T: DeserializeOwned + Default>(
    file: &Path,
    text: Option<&str>,
    env: Environment,
    validate: impl Fn(&T) -> Vec<ConfigProblem>,
) -> Result<T, ConfigError> {
    let valid = |config: T| match validate(&config) {
        problems if problems.is_empty() => Ok(config),
        problems => Err(ConfigError::new(problems)),
    };
    let Some(text) = text else {
        return valid(T::default());
    };
    let mut document = parse(text).map_err(|p| ConfigError::new(vec![p]).in_file(file, |_| None))?;
    let read = interpolate_document(&mut document, env).and_then(|()| match &document.root {
        None | Some(Node::Null) => valid(T::default()),
        Some(root) => bind(root).and_then(&valid),
    });
    read.map_err(|e| {
        let source = Source::new(&document);
        e.in_file(file, |path| source.position(path))
    })
}

/// Java's `ConfigFiles.optional`: `default` in the working directory, which may be absent, unless
/// the variable names another file. That one must exist, since falling back to `defaults` would drop
/// an operator's settings unseen.
pub fn optional_file(env: Environment, variable: &str, default: &str, defaults: &str) -> Result<PathBuf, ConfigError> {
    let Some(configured) = env(variable).filter(|c| !is_blank(c)) else {
        return Ok(PathBuf::from(default));
    };
    let path = PathBuf::from(java_strip(&configured));
    if !path.is_file() {
        return Err(ConfigError::message(format!(
            "{variable} names {}, which is not a file. Create it, or leave {variable} unset to run on {defaults}.",
            std::path::absolute(&path).unwrap_or_else(|_| path.clone()).display()
        )));
    }
    Ok(path)
}

/// The settings of a process that has only this file: the one the variable names, or `default`, or
/// what it does without one. Also the file, and whether it was there to be read.
pub fn load_optional<T: DeserializeOwned + Default>(
    env: Environment,
    variable: &str,
    default: &str,
    validate: impl Fn(&T) -> Vec<ConfigProblem>,
) -> Result<(T, PathBuf, bool), ConfigError> {
    let file = optional_file(env, variable, default, "the built-in defaults")?;
    let text = match std::fs::read(&file) {
        Ok(bytes) => Some(decode(&file, bytes)?),
        // One that the variable names was there a moment ago, and is never left out unseen
        Err(e) if e.kind() == io::ErrorKind::NotFound && env(variable).is_none_or(|c| is_blank(&c)) => {
            tracing::info!("There is no {}; running on the built-in defaults", file.display());
            None
        }
        Err(e) => return Err(ConfigError::message(format!("cannot read {}: {e}", file.display()))),
    };
    let config = load(&file, text.as_deref(), env, validate)?;
    Ok((config, file, text.is_some()))
}
