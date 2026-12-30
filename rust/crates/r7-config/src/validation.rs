//! Problems found in bound settings, each under the path of the setting, and the checks that settings
//! share.

use std::time::Duration;

use crate::human_units::{format_duration, format_size};
use crate::problem::ConfigProblem;

/// Longer than any timeout is meant to be.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(24 * 86_400);

/// The value an [`Validation::invalid`] message must not repeat: a secret.
pub const REDACTED: &str = "<redacted>";

/// Problems collected under a path; [`Validation::nested`] gives a view that adds to the same
/// problems under a longer one.
pub struct Validation<'a> {
    prefix: String,
    problems: &'a mut Vec<ConfigProblem>,
    /// Settings whose value a message never repeats.
    sensitive: Vec<String>,
}

impl<'a> Validation<'a> {
    pub fn new(problems: &'a mut Vec<ConfigProblem>) -> Self {
        Validation {
            prefix: String::new(),
            problems,
            sensitive: Vec::new(),
        }
    }

    /// A view under `prefix`, which may be empty for the root.
    pub fn at(problems: &'a mut Vec<ConfigProblem>, prefix: impl Into<String>) -> Self {
        Validation {
            prefix: prefix.into(),
            problems,
            sensitive: Vec::new(),
        }
    }

    pub fn nested(&mut self, segment: &str) -> Validation<'_> {
        Validation {
            prefix: if self.prefix.is_empty() {
                segment.to_owned()
            } else {
                format!("{}.{segment}", self.prefix)
            },
            problems: self.problems,
            sensitive: Vec::new(),
        }
    }

    /// Marks settings whose value a message never repeats: a secret, or a pattern that matches
    /// one. Config errors reach stderr and the logs.
    pub fn sensitive(&mut self, fields: &[&str]) -> &mut Self {
        self.sensitive.extend(fields.iter().map(|f| (*f).to_owned()));
        self
    }

    pub fn is_sensitive(&self, field: &str) -> bool {
        self.sensitive.iter().any(|f| f == field)
    }

    /// The path this reports under, or `None` at the root.
    pub fn path(&self) -> Option<&str> {
        (!self.prefix.is_empty()).then_some(self.prefix.as_str())
    }

    pub fn has_errors(&self) -> bool {
        !self.problems.is_empty()
    }

    /// A problem with `field` here, or with this path itself for `None` or a blank field.
    pub fn error(&mut self, field: Option<&str>, message: impl Into<String>) {
        let path = match field {
            Some(field) if !field.trim().is_empty() => {
                if self.prefix.is_empty() {
                    Some(field.to_owned())
                } else {
                    Some(format!("{}.{field}", self.prefix))
                }
            }
            _ => self.path().map(str::to_owned),
        };
        self.problems.push(ConfigProblem::new(path, message));
    }

    pub fn field_error(&mut self, field: &str, message: impl Into<String>) {
        self.error(Some(field), message);
    }

    /// `problem` as it is, its path already whole.
    pub fn add(&mut self, problem: ConfigProblem) {
        self.problems.push(problem);
    }

    /// Each of `problems` under this path.
    pub fn add_all_under(&mut self, problems: Vec<ConfigProblem>) {
        for problem in problems {
            self.problems.push(problem.under(&self.prefix));
        }
    }

    pub fn required<T>(&mut self, field: &str, value: Option<T>) -> &mut Self {
        if value.is_none() {
            self.field_error(field, format!("'{field}' is required"));
        }
        self
    }

    pub fn not_blank(&mut self, field: &str, value: Option<&str>) -> &mut Self {
        match value {
            None => self.field_error(field, format!("'{field}' is required")),
            Some(value) if is_blank(value) => self.field_error(field, format!("'{field}' cannot be blank")),
            Some(_) => {}
        }
        self
    }

    /// A list holding an empty entry (a bare `-` or `null`), refused at the list.
    pub fn no_empty_entries<T>(&mut self, field: &str, value: Option<&[Option<T>]>, what: &str) -> &mut Self {
        if value.is_some_and(|entries| entries.iter().any(Option::is_none)) {
            self.field_error(field, format!("holds an empty entry: give {what}, or remove the entry"));
        }
        self
    }

    pub fn not_empty<T>(&mut self, field: &str, value: Option<&[T]>) {
        if value.is_none_or(<[T]>::is_empty) {
            self.field_error(field, format!("'{field}' cannot be an empty list"));
        }
    }

    /// `message`, followed by the text value quoted unless it is absent or a secret.
    pub fn invalid_text(&mut self, field: &str, value: Option<&str>, message: &str) {
        match value {
            Some(value) if value != REDACTED && !self.is_sensitive(field) => {
                self.field_error(field, format!("{message}, got '{value}'"))
            }
            _ => self.field_error(field, message),
        }
    }

    /// `message`, followed by a value that is not text (a number, a duration) as a config file
    /// writes it, unless it is absent.
    pub fn invalid_value(&mut self, field: &str, value: Option<&str>, message: &str) {
        match value {
            Some(value) if !self.is_sensitive(field) => self.field_error(field, format!("{message}, got {value}")),
            _ => self.field_error(field, message),
        }
    }

    pub fn require_positive_int(&mut self, field: &str, value: Option<i64>) -> &mut Self {
        if value.is_none_or(|v| v <= 0) {
            let got = value.map_or_else(|| "nothing".to_owned(), |v| v.to_string());
            self.field_error(field, format!("'{field}' must be a positive integer value, got: {got}"));
        }
        self
    }

    pub fn require_positive_duration(&mut self, field: &str, value: Option<Duration>, max: Duration) -> &mut Self {
        match value {
            None => self.field_error(field, format!("'{field}' must be a positive duration, got: nothing")),
            Some(v) if v.is_zero() => self.field_error(
                field,
                format!("'{field}' must be a positive duration, got: {}", format_duration(v)),
            ),
            Some(v) => {
                self.at_most_duration(field, Some(v), max);
            }
        }
        self
    }

    /// Refuses a duration longer than `max`. Nothing is reported for `None`.
    pub fn at_most_duration(&mut self, field: &str, value: Option<Duration>, max: Duration) -> &mut Self {
        if let Some(v) = value.filter(|v| *v > max) {
            self.field_error(
                field,
                format!(
                    "'{field}' exceeds maximum allowed duration of {}, got: {}",
                    format_duration(max),
                    format_duration(v)
                ),
            );
        }
        self
    }

    pub fn require_positive_size(&mut self, field: &str, value: Option<u64>) -> &mut Self {
        if value.is_none_or(|v| v == 0) {
            let got = value.map_or_else(|| "nothing".to_owned(), format_size);
            self.field_error(field, format!("'{field}' must be a positive data size, got: {got}"));
        }
        self
    }

    pub fn at_most_max_timeout(&mut self, field: &str, value: Option<Duration>) -> &mut Self {
        if let Some(value) = value
            && value > MAX_TIMEOUT
        {
            let (max, value) = (format_duration(MAX_TIMEOUT), format_duration(value));
            self.field_error(field, format!("'{field}' must not exceed {max}, got: {value}"));
        }
        self
    }

    /// Text a filter sets as a header, cookie or query parameter value: no control character but a
    /// tab.
    pub fn safe_header_text(&mut self, field: &str, value: Option<&str>) -> &mut Self {
        if let Some(value) = value
            && let Some((index, c)) = value
                .chars()
                .enumerate()
                .find(|(_, c)| c.is_ascii_control() && *c != '\t')
        {
            self.invalid_text(
                field,
                Some(value),
                &format!(
                    "character U+{:04X} at index {index} cannot appear in an HTTP header, cookie, or query parameter value",
                    u32::from(c)
                ),
            );
        }
        self
    }

    /// An HTTP token (RFC 9110 §5.6.2): letters, digits and `!#$%&'*+-.^_`|~`.
    pub fn http_token(&mut self, field: &str, value: Option<&str>) -> &mut Self {
        let Some(value) = value else {
            return self;
        };
        if value.is_empty() {
            self.invalid_text(
                field,
                Some(value),
                "must not be empty; an HTTP token requires at least one character",
            );
            return self;
        }
        if let Some((index, c)) = value.chars().enumerate().find(|(_, c)| !is_token_char(*c)) {
            self.invalid_text(
                field,
                Some(&shown_to(value, index)),
                &format!(
                    "character '{c}' at index {index} is not a valid HTTP token character; names may only contain letters, digits, and !#$%&'*+-.^_`|~"
                ),
            );
        }
        self
    }

    /// A value that must not hold `forbidden`, such as a `;` in a cookie attribute.
    pub fn excludes_char(&mut self, field: &str, value: Option<&str>, forbidden: char, reason: &str) -> &mut Self {
        if let Some(value) = value
            && value.contains(forbidden)
        {
            self.invalid_text(field, Some(value), reason);
        }
        self
    }
}

/// `name` as far as its character at `index`, which no such name can hold: `X-Key: secret` as a
/// name would show the secret.
pub fn shown_to(name: &str, index: usize) -> String {
    let mut shown: String = name.chars().take(index + 1).collect();
    if shown.len() < name.len() {
        shown.push('\u{2026}');
    }
    shown
}

/// Whether a `Host` header without its port could be this: a name, or an IP address, an IPv6 one
/// with or without its brackets.
pub fn is_host_name(host: &str) -> bool {
    let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    bare.parse::<std::net::Ipv6Addr>().is_ok()
        || (!host.is_empty()
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-._~%!$&'()+;=".contains(c)))
}

pub fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c)
}

/// Nothing but whitespace.
pub fn is_blank(text: &str) -> bool {
    text.trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_nest() {
        let mut problems = Vec::new();
        let mut root = Validation::new(&mut problems);
        root.error(None, "file");
        root.nested("routes").nested("api").field_error("id", "bad");
        root.nested("routes").error(Some(" "), "blank field");
        let paths: Vec<_> = problems.iter().map(|p| p.path.clone()).collect();
        assert_eq!(
            paths,
            [None, Some("routes.api.id".to_owned()), Some("routes".to_owned())]
        );
    }

    #[test]
    fn a_sensitive_value_is_never_repeated() {
        let mut problems = Vec::new();
        let mut v = Validation::new(&mut problems);
        v.sensitive(&["password", "value"]);
        v.invalid_text("password", Some("hunter2"), "bad text");
        v.invalid_value("password", Some("42"), "bad number");
        v.safe_header_text("value", Some("a\r\nb"));
        v.http_token("value", Some("not a token"));
        v.invalid_text("name", Some("shown"), "plain");
        v.invalid_text("name", Some(REDACTED), "redacted");
        v.invalid_value("count", Some("7"), "plain number");
        let messages: Vec<String> = problems.iter().map(|p| p.message.clone()).collect();
        for secret in ["hunter2", "42", "a\r\nb", "not a token"] {
            assert!(messages.iter().all(|m| !m.contains(secret)), "{secret} in {messages:?}");
        }
        assert!(messages.len() >= 6, "{messages:?}");
        assert!(messages.contains(&"plain, got 'shown'".to_owned()), "{messages:?}");
        assert!(messages.contains(&"redacted".to_owned()), "{messages:?}");
        assert!(messages.contains(&"plain number, got 7".to_owned()), "{messages:?}");
    }

    #[test]
    fn a_name_is_shown_up_to_what_is_wrong_with_it() {
        let mut problems = Vec::new();
        let mut v = Validation::new(&mut problems);
        v.http_token("name", Some("X-Key: hunter2"));
        v.http_token("name", Some("X-Key:"));
        assert!(problems[0].message.ends_with(", got 'X-Key:\u{2026}'"), "{problems:?}");
        assert!(problems[1].message.ends_with(", got 'X-Key:'"), "{problems:?}");
    }

    #[test]
    fn a_header_value_may_be_any_text_without_control_characters() {
        let mut problems = Vec::new();
        Validation::new(&mut problems).safe_header_text("id", Some("caf\u{e9} \u{20ac}\t\u{1F600}"));
        assert!(problems.is_empty());
        Validation::new(&mut problems).safe_header_text("id", Some("\u{1F600}\r"));
        assert!(
            problems[0].message.starts_with("character U+000D at index 1 "),
            "{}",
            problems[0].message
        );
    }
}
