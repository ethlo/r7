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
    java_only_syntax(expression)?;
    let regex = fancy_regex::Regex::new(expression).map_err(|e| e.to_string())?;
    // Java refuses a group name used twice; the engine takes the last
    let mut names = std::collections::HashSet::new();
    if let Some(name) = regex.capture_names().flatten().find(|name| !names.insert(*name)) {
        return Err(format!("Named capturing group <{name}> is already defined"));
    }
    Ok(regex)
}

/// Syntax the engine reads and `java.util.regex` refuses: Python's `(?P<name>...)`, `(?P=name)`
/// and `(?P>name)`, a group name that is not a Latin letter then Latin letters and digits (no
/// `_`), and `\K`. A pattern Java refuses must be refused here too, or a config that starts on
/// one gateway fails on the other.
fn java_only_syntax(expression: &str) -> Result<(), String> {
    let chars: Vec<char> = expression.chars().collect();
    let name_ok = |name: &[char]| {
        name.first().is_some_and(char::is_ascii_alphabetic) && name.iter().all(char::is_ascii_alphanumeric)
    };
    // The group name starting at `from`, up to its closing `>`
    let name_at = |from: usize| -> Option<&[char]> {
        let end = chars[from..].iter().position(|c| *c == '>')?;
        Some(&chars[from..from + end])
    };
    let mut class_depth = 0usize;
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                match chars.get(i + 1) {
                    Some('K') => {
                        return Err(format!("Illegal/unsupported escape sequence near index {}", i + 1));
                    }
                    Some('k')
                        if class_depth == 0
                            && chars.get(i + 2) == Some(&'<')
                            && !name_at(i + 3).is_some_and(name_ok) =>
                    {
                        return Err(format!("named capturing group is missing trailing '>' near index {i}"));
                    }
                    _ => {}
                }
                i += 2;
                continue;
            }
            '[' => class_depth += 1,
            ']' if class_depth > 0 => class_depth -= 1,
            '(' if class_depth == 0 && chars.get(i + 1) == Some(&'?') => match chars.get(i + 2) {
                Some('P') => return Err(format!("Unknown inline modifier near index {}", i + 2)),
                Some('<') if !matches!(chars.get(i + 3), Some('=' | '!')) && !name_at(i + 3).is_some_and(name_ok) => {
                    return Err(format!(
                        "capturing group name does not start with a Latin letter near index {}",
                        i + 3
                    ));
                }
                _ => {}
            },
            _ => {}
        }
        i += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_java_refuses_is_refused() {
        for refused in [
            "(?P<id>\\d+)",
            "(?P=id)",
            "(?<my_id>x)",
            "(?<1a>x)",
            "a\\Kb",
            "(?<id>x)\\k<i_d>",
            "[\\K]",
        ] {
            assert!(compile(refused).is_err(), "{refused}");
        }
        for taken in ["(?<id>\\d+)\\k<id>", "(?<=a)b(?<!c)", "[(?P<x>)]", "^/api/(?<rest>.*)$"] {
            assert!(compile(taken).is_ok(), "{taken}");
        }
    }
}
