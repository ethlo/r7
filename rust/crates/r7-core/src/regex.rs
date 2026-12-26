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
        // The engine's description can quote the pattern, so a sensitive one gets none of it
        let message = if v.is_sensitive(field) {
            format!("the pattern {}", INVALID.trim_end_matches(": "))
        } else {
            format!("'{expression}' {INVALID}{description}")
        };
        v.field_error(field, message);
    }
}

/// The compiled pattern, or the engine's description of why it is refused.
pub fn compile(expression: &str) -> Result<fancy_regex::Regex, String> {
    let regex = fancy_regex::Regex::new(expression).map_err(|e| e.to_string())?;
    // Java refuses a group name used twice; the engine takes the last
    let mut names = std::collections::HashSet::new();
    if let Some(name) = regex.capture_names().flatten().find(|name| !names.insert(*name)) {
        return Err(format!("Named capturing group <{name}> is already defined"));
    }
    Ok(regex)
}
