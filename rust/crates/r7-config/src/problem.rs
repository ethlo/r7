//! What is wrong with a configuration, and how it is printed: one line per problem,
//! `file:line:column: path: message`, in file order, then a count.

use std::fmt;
use std::path::{Path, PathBuf};

/// Where in a file something was written, both counted from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    pub line: u32,
    pub column: u32,
}

/// One thing wrong with a configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigProblem {
    /// The setting it is about, as an operator reads it (`routes.api.filters[0].AddRequestHeader.name`),
    /// or `None` for the file as a whole.
    pub path: Option<String>,
    /// Where it was written, when that is known without a path to look up.
    pub position: Option<Position>,
    pub message: String,
}

impl ConfigProblem {
    /// A blank path is the file as a whole, as in Java's `ConfigProblem.of`.
    pub fn new(path: Option<String>, message: impl Into<String>) -> Self {
        ConfigProblem {
            path: path.filter(|p| !p.trim().is_empty()),
            position: None,
            message: message.into(),
        }
    }

    /// The same problem, one level deeper: `prefix` put in front of its path.
    pub fn under(mut self, prefix: &str) -> Self {
        if prefix.trim().is_empty() {
            return self;
        }
        self.path = Some(match self.path {
            Some(path) => format!("{prefix}.{path}"),
            None => prefix.to_owned(),
        });
        self
    }
}

/// Every problem found in a configuration, and the file they are in when it is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub problems: Vec<ConfigProblem>,
    pub file: Option<PathBuf>,
}

impl ConfigError {
    pub fn new(problems: Vec<ConfigProblem>) -> Self {
        ConfigError { problems, file: None }
    }

    /// A problem with no path: one about a value on its own, before it is placed in a file.
    pub fn message(message: impl Into<String>) -> Self {
        ConfigError::new(vec![ConfigProblem::new(None, message)])
    }

    pub fn at(path: impl Into<String>, message: impl Into<String>) -> Self {
        ConfigError::new(vec![ConfigProblem::new(Some(path.into()), message)])
    }

    /// The same problems, each one level deeper (see [`ConfigProblem::under`]).
    pub fn under(self, prefix: &str) -> Self {
        ConfigError {
            problems: self.problems.into_iter().map(|p| p.under(prefix)).collect(),
            file: self.file,
        }
    }

    /// The same problems, known to be in `file`, each placed by `position_of` when it has no
    /// position of its own. A file named already is kept: the innermost one is where they are.
    pub fn in_file(mut self, file: &Path, position_of: impl Fn(&str) -> Option<Position>) -> Self {
        if self.file.is_some() {
            return self;
        }
        for problem in &mut self.problems {
            if problem.position.is_none() {
                problem.position = problem.path.as_deref().and_then(&position_of);
            }
        }
        self.file = Some(file.to_path_buf());
        self
    }

    /// One line per problem, in the order they are in the file (those placed nowhere first), then
    /// a line counting them when the file is known.
    pub fn lines(&self) -> Vec<String> {
        let mut located: Vec<&ConfigProblem> = self.problems.iter().collect();
        // Stable, as Java's sort is: problems at the same place keep the order they were found in
        located.sort_by_key(|p| p.position.map_or((0, 0), |pos| (pos.line, pos.column)));
        let file = self.file.as_ref().map(|f| f.display().to_string());
        let mut lines: Vec<String> = located.into_iter().map(|p| format_line(file.as_deref(), p)).collect();
        if let Some(file) = file {
            let n = self.problems.len();
            lines.push(format!("{file}: {n} {}", if n == 1 { "error" } else { "errors" }));
        }
        lines
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.lines().join("\n"))
    }
}

impl std::error::Error for ConfigError {}

fn format_line(file: Option<&str>, problem: &ConfigProblem) -> String {
    let mut line = String::new();
    if let Some(file) = file {
        line.push_str(file);
        if let Some(pos) = problem.position {
            line.push_str(&format!(":{}:{}", pos.line, pos.column));
        }
        line.push_str(": ");
    }
    if let Some(path) = &problem.path {
        line.push_str(path);
        line.push_str(": ");
    }
    // After a file or a path the message continues the line; on its own it is a sentence.
    if file.is_some() || problem.path.is_some() {
        line.push_str(&sentence(&problem.message));
    } else {
        line.push_str(&problem.message);
    }
    // One problem, one line: a value quoted in the message can hold line breaks
    line.replace('\r', "\\r").replace('\n', "\\n")
}

/// `message` to continue a line: its first word lower-cased when it is an ordinary capitalised
/// word ("Unknown filter"), and left alone when it is a name ("RewritePath", "HTTP",
/// "R7_SERVER_CONFIG").
pub fn sentence(message: &str) -> String {
    let chars: Vec<char> = message.chars().collect();
    let end = chars
        .iter()
        .take_while(|c| java_letter_or_digit(**c) || **c == '_')
        .count();
    if end == 0 || !chars[0].is_uppercase() || !chars[1..end].iter().all(|c| c.is_lowercase()) {
        return message.to_owned();
    }
    let mut out: String = chars[0].to_lowercase().collect();
    out.extend(&chars[1..]);
    out
}

fn java_letter_or_digit(c: char) -> bool {
    c.is_alphanumeric()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_ordinary_capitalised_first_word_is_lower_cased() {
        assert_eq!(sentence("Unknown filter"), "unknown filter");
        assert_eq!(sentence("A RewritePath"), "a RewritePath");
        assert_eq!(sentence("RewritePath must"), "RewritePath must");
        assert_eq!(sentence("HTTP status"), "HTTP status");
        assert_eq!(sentence("R7_SERVER_CONFIG names"), "R7_SERVER_CONFIG names");
    }

    #[test]
    fn problems_print_one_per_line_in_file_order_with_a_count() {
        let error = ConfigError::new(vec![
            ConfigProblem::new(
                Some("routes.tenants.routes.a.match[0].Path.path".into()),
                "Must not be blank",
            ),
            ConfigProblem::new(
                Some("routes.api.v1.filters[0].AddQueryParameter.name".into()),
                "'name' is required",
            ),
            ConfigProblem::new(None, "No routes defined"),
        ])
        .in_file(Path::new("routes.yaml"), |path| match path {
            "routes.tenants.routes.a.match[0].Path.path" => Some(Position { line: 10, column: 15 }),
            "routes.api.v1.filters[0].AddQueryParameter.name" => Some(Position { line: 4, column: 9 }),
            _ => None,
        });
        assert_eq!(
            error.lines(),
            vec![
                "routes.yaml: no routes defined",
                "routes.yaml:4:9: routes.api.v1.filters[0].AddQueryParameter.name: 'name' is required",
                "routes.yaml:10:15: routes.tenants.routes.a.match[0].Path.path: must not be blank",
                "routes.yaml: 3 errors",
            ]
        );
    }

    #[test]
    fn without_a_file_a_line_is_the_path_and_the_message() {
        assert_eq!(
            ConfigError::at("a.b", "Must be positive").to_string(),
            "a.b: must be positive"
        );
        assert_eq!(
            ConfigError::message("No routes file at /x").to_string(),
            "No routes file at /x"
        );
    }

    #[test]
    fn a_blank_path_is_the_file_as_a_whole() {
        assert_eq!(ConfigError::at("", "Must be positive").to_string(), "Must be positive");
        assert_eq!(
            ConfigError::at(" ", "Must be positive")
                .in_file(Path::new("server.yaml"), |_| None)
                .lines()[0],
            "server.yaml: must be positive"
        );
    }

    #[test]
    fn a_line_break_in_a_message_stays_on_its_line() {
        let error = ConfigError::at("a.b", "'1\n2' is not a duration").in_file(Path::new("server.yaml"), |_| None);
        assert_eq!(error.lines()[0], "server.yaml: a.b: '1\\n2' is not a duration");
    }
}
