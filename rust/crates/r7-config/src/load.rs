//! Reads one configuration file: parsed, its variables filled in, bound and validated.

use std::path::Path;

use serde::de::DeserializeOwned;

use crate::bind::bind;
use crate::problem::{ConfigError, ConfigProblem};
use crate::source::{Source, interpolate_document};
use crate::yaml::{Node, parse};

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
