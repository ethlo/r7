//! `${NAME}` and `${NAME:default}` in a config value, replaced from the environment; `$${...}`
//! for the literal text `${...}`.

use crate::problem::ConfigError;

/// Replaces every reference in `input`, looking each name up with `lookup`, the way the Java
/// implementation's `EnvInterpolator` does: references are found left to right, a name ends at
/// the first `:` (what follows is the default, which may be empty), and a reference is never
/// nested. Unlike Java, there are no JVM system properties to fall back on.
pub fn interpolate(input: &str, lookup: impl Fn(&str) -> Option<String>) -> Result<String, ConfigError> {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        // As the pattern (\$?)\$\{([^}]+)} matches: an escape first, then a reference
        let found = if bytes[i] == b'$' {
            reference_at(bytes, i + 1)
                .map(|end| (true, end))
                .or_else(|| reference_at(bytes, i).map(|end| (false, end)))
        } else {
            None
        };
        let Some((escaped, end)) = found else {
            i += 1;
            continue;
        };
        out.push_str(&input[copied..i]);
        let body_start = if escaped { i + 3 } else { i + 2 };
        let body = &input[body_start..end - 1];
        if escaped {
            out.push_str("${");
            out.push_str(body);
            out.push('}');
        } else {
            let (name, default) = match body.find(':') {
                Some(colon) => (&body[..colon], Some(&body[colon + 1..])),
                None => (body, None),
            };
            match (lookup(name), default) {
                (Some(value), _) => out.push_str(&value),
                (None, Some(default)) => out.push_str(default),
                (None, None) => {
                    return Err(ConfigError::message(format!(
                        "${{{name}}} is not set, and the reference gives no default (write ${{{name}:default}} for one)"
                    )));
                }
            }
        }
        copied = end;
        i = end;
    }
    out.push_str(&input[copied..]);
    Ok(out)
}

/// Where a `${...}` reference starting at `at` ends (just past its `}`), if one starts there.
fn reference_at(bytes: &[u8], at: usize) -> Option<usize> {
    if bytes.get(at) != Some(&b'$') || bytes.get(at + 1) != Some(&b'{') {
        return None;
    }
    let close = bytes[at + 2..].iter().position(|b| *b == b'}')?;
    (close > 0).then_some(at + 2 + close + 1)
}

/// [`interpolate`] against the process environment.
pub fn interpolate_env(input: &str) -> Result<String, ConfigError> {
    interpolate(input, |name| std::env::var(name).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(name: &str) -> Option<String> {
        match name {
            "HOST" => Some("api.example.com".into()),
            "EMPTY" => Some(String::new()),
            "DOLLAR" => Some("a$b\\c".into()),
            _ => None,
        }
    }

    #[test]
    fn replaces_references_and_takes_defaults() {
        assert_eq!(
            interpolate("http://${HOST}:${PORT:8080}/", env).unwrap(),
            "http://api.example.com:8080/"
        );
        assert_eq!(interpolate("${EMPTY:x}", env).unwrap(), "");
        assert_eq!(interpolate("${NOPE:}", env).unwrap(), "");
        assert_eq!(interpolate("${NOPE:a:b}", env).unwrap(), "a:b");
        assert_eq!(interpolate("${DOLLAR}", env).unwrap(), "a$b\\c");
    }

    #[test]
    fn an_escape_is_the_literal_reference() {
        assert_eq!(interpolate("$${HOST}", env).unwrap(), "${HOST}");
        assert_eq!(interpolate("$$${HOST}", env).unwrap(), "$${HOST}");
        assert_eq!(interpolate("$${HOST}${HOST}", env).unwrap(), "${HOST}api.example.com");
    }

    #[test]
    fn what_is_not_a_reference_stays() {
        assert_eq!(interpolate("${}", env).unwrap(), "${}");
        assert_eq!(interpolate("${HOST", env).unwrap(), "${HOST");
        assert_eq!(interpolate("$HOST {x}", env).unwrap(), "$HOST {x}");
    }

    #[test]
    fn a_name_runs_to_the_first_closing_brace() {
        assert_eq!(
            interpolate("${a${HOST}", env).unwrap_err().to_string(),
            "${a${HOST} is not set, and the reference gives no default (write ${a${HOST:default} for one)"
        );
    }

    #[test]
    fn a_missing_reference_without_a_default_is_refused() {
        assert_eq!(
            interpolate("x${MISSING}", env).unwrap_err().to_string(),
            "${MISSING} is not set, and the reference gives no default (write ${MISSING:default} for one)"
        );
    }
}
