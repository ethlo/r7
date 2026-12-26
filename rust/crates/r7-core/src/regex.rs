//! Regular expressions in config. Java compiles them with `java.util.regex`; Rust with
//! `fancy-regex`, which reads the same syntax for what r7's settings use (classes, groups,
//! anchors, lookaround, backreferences). A pattern either refuses is refused at startup. The
//! description after "is not a valid regular expression: " is each engine's own.

use r7_config::validation::Validation;

/// The text that comes before an engine's own description of why a pattern is refused.
pub const INVALID: &str = "is not a valid regular expression: ";

/// Java's `ValidatorUtils.requiredRegexp`: present, not blank, and compiling.
pub fn required_regexp(v: &mut Validation, field: &str, expression: Option<&str>) {
    v.not_blank(field, expression);
    if let Some(expression) = expression.filter(|e| !r7_config::validation::is_blank(e))
        && let Err(description) = compile(expression)
    {
        let subject = if v.is_sensitive(field) {
            "the pattern".to_owned()
        } else {
            format!("'{expression}'")
        };
        v.field_error(field, format!("{subject} {INVALID}{description}"));
    }
}

/// The compiled pattern, or the engine's description of why it is refused.
pub fn compile(expression: &str) -> Result<fancy_regex::Regex, String> {
    fancy_regex::Regex::new(expression).map_err(|e| e.to_string())
}
