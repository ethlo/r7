//! Regular expressions in config. Java compiles them with `java.util.regex`; Rust with
//! `fancy-regex`, which reads the same syntax for what r7's settings use (classes, groups,
//! anchors, lookaround, backreferences, and `\Q...\E` once translated). A pattern either refuses
//! is refused at startup. The description after "is not a valid regular expression: " is each engine's own.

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
    let translated = for_the_engine(expression)?;
    let regex = fancy_regex::Regex::new(&translated).map_err(|e| e.to_string())?;
    // Java refuses a group name used twice; the engine takes the last
    let mut names = std::collections::HashSet::new();
    if let Some(name) = regex.capture_names().flatten().find(|name| !names.insert(*name)) {
        return Err(format!("Named capturing group <{name}> is already defined"));
    }
    Ok(regex)
}

/// The pattern as the engine reads it, or Java's refusal. Java's `\Q...\E` quoting, which the
/// engine lacks, becomes escaped literals. Refused, as Java refuses them, are syntax the engine
/// reads and `java.util.regex` does not: Python's `(?P<name>...)`, `(?P=name)` and `(?P>name)`,
/// a group name that is not a Latin letter then Latin letters and digits (no `_`), and an escaped
/// letter Java does not know (`\K`, `\g`, `\O`). A
/// pattern Java refuses must be refused here too, or a config that starts on one gateway fails
/// on the other. Quoted text, and a comment while the `x` flag is on, are never read as syntax.
/// Whether `java.util.regex` reads `\` then `letter` as an escape, inside a character class or
/// outside one. It refuses every other letter, where the engine may read some (`\K`, `\g`, `\O`).
/// The inline flags `java.util.regex` reads, and the `-` that turns the ones after it off.
const JAVA_FLAGS: &str = "Ucdimsux-";

fn java_escape(letter: char, in_class: bool) -> bool {
    const ANYWHERE: &str = "DHNPQSVWacdefhnprstuvwx";
    const OUTSIDE_ONLY: &str = "ABGRXZbkz";
    ANYWHERE.contains(letter) || (!in_class && OUTSIDE_ONLY.contains(letter))
}

fn for_the_engine(expression: &str) -> Result<String, String> {
    let chars: Vec<char> = expression.chars().collect();
    let name_ok = |name: &[char]| {
        name.first().is_some_and(char::is_ascii_alphabetic) && name.iter().all(char::is_ascii_alphanumeric)
    };
    // The group name starting at `from`, up to its closing `>`
    let name_at = |from: usize| -> Option<&[char]> {
        let end = chars[from..].iter().position(|c| *c == '>')?;
        Some(&chars[from..from + end])
    };
    let mut out = String::with_capacity(expression.len());
    let mut class_depth = 0usize;
    // Whether `x` (comments) is on, and what it was outside each open group
    let mut comments = false;
    let mut outer: Vec<bool> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' => match chars.get(i + 1) {
                Some('Q') => {
                    let from = i + 2;
                    let to = (from..chars.len())
                        .find(|&j| chars[j] == '\\' && chars.get(j + 1) == Some(&'E'))
                        .unwrap_or(chars.len());
                    for &q in &chars[from..to] {
                        if q.is_alphanumeric() {
                            out.push(q);
                        } else {
                            out.push_str(&format!("\\x{{{:X}}}", u32::from(q)));
                        }
                    }
                    i = to + 2;
                    continue;
                }
                // Java's control character: the next character with bit 6 flipped
                Some('c') if i + 2 < chars.len() => {
                    out.push_str(&format!("\\x{{{:X}}}", u32::from(chars[i + 2]) ^ 64));
                    i += 3;
                    continue;
                }
                Some(&letter) if letter.is_ascii_alphabetic() && !java_escape(letter, class_depth > 0) => {
                    return Err(format!("Illegal/unsupported escape sequence near index {}", i + 1));
                }
                Some('k')
                    if class_depth == 0 && chars.get(i + 2) == Some(&'<') && !name_at(i + 3).is_some_and(name_ok) =>
                {
                    return Err(format!("named capturing group is missing trailing '>' near index {i}"));
                }
                Some(&next) => {
                    out.push(c);
                    out.push(next);
                    i += 2;
                    continue;
                }
                None => {}
            },
            // Java reads a comment inside a class too
            // Left out: the engine keeps `#` and blanks inside a class as characters
            '#' if comments => {
                i = (i..chars.len())
                    .find(|&j| chars[j] == '\n')
                    .map_or(chars.len(), |j| j + 1);
                continue;
            }
            ' ' | '\t' | '\n' | '\u{B}' | '\u{C}' | '\r' if comments && class_depth > 0 => {
                i += 1;
                continue;
            }
            '[' => class_depth += 1,
            ']' if class_depth > 0 => class_depth -= 1,
            '(' if class_depth == 0 => {
                if chars.get(i + 1) == Some(&'?') {
                    match chars.get(i + 2) {
                        // Python's named groups, and conditionals, which the engine reads
                        Some('P' | '(') => return Err(format!("Unknown inline modifier near index {}", i + 2)),
                        Some('<')
                            if !matches!(chars.get(i + 3), Some('=' | '!')) && !name_at(i + 3).is_some_and(name_ok) =>
                        {
                            return Err(format!(
                                "capturing group name does not start with a Latin letter near index {}",
                                i + 3
                            ));
                        }
                        _ => {}
                    }
                    // Inline flags: `(?x)` holds to the end of the group it is in, `(?x:...)` inside
                    let flags_end = (i + 2..chars.len()).find(|&j| !chars[j].is_ascii_alphabetic() && chars[j] != '-');
                    if let Some(end) = flags_end.filter(|&j| matches!(chars[j], ')' | ':')) {
                        let flags: String = chars[i + 2..end].iter().collect();
                        // Java's flags, and a second `-`, which Java refuses
                        if let Some(bad) = flags
                            .char_indices()
                            .find(|&(at, f)| !JAVA_FLAGS.contains(f) || (f == '-' && flags[..at].contains('-')))
                        {
                            return Err(format!("Unknown inline modifier near index {}", i + 2 + bad.0));
                        }
                        let (on, off) = flags.split_once('-').unwrap_or((&flags, ""));
                        let mut now = comments;
                        if on.contains('x') {
                            now = true;
                        }
                        if off.contains('x') {
                            now = false;
                        }
                        if chars[end] == ':' {
                            outer.push(comments);
                        }
                        comments = now;
                        // The engine reads `i`, `m`, `s` and `x` as Java does. `d` (only `\n` ends a
                        // line) is the engine's way already; `u` and `U` (Unicode case and classes)
                        // and `c` (canonical equivalence) have no engine flag and are left out.
                        let kept = |set: &str| -> String { set.chars().filter(|f| "imsx".contains(*f)).collect() };
                        let (on, off) = (kept(on), kept(off));
                        let mut flags = on;
                        if !off.is_empty() {
                            flags.push('-');
                            flags.push_str(&off);
                        }
                        if chars[end] == ':' {
                            out.push_str(&format!("(?{flags}:"));
                        } else if flags.is_empty() {
                            // Still a group to the engine, so the tokens on either side stay apart
                            // (`\1(?d)0` is not `\10`) and a quantifier after it is refused as Java
                            // refuses it: a flag the group sets already
                            out.push_str(if now { "(?x)" } else { "(?-x)" });
                        } else {
                            out.push_str(&format!("(?{flags})"));
                        }
                        i = end + 1;
                        continue;
                    }
                }
                outer.push(comments);
            }
            ')' if class_depth == 0 => {
                if let Some(was) = outer.pop() {
                    comments = was;
                }
            }
            _ => {}
        }
        out.push(c);
        i += 1;
    }
    Ok(out)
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
            "\\Qa\\E\\K",
            "a\\gb",
            "a\\g{1}",
            "a\\Ob",
            "[\\g]",
            "[\\O]",
            "[\\G]",
            "[\\b]",
            "(?R)a",
            "(?R:a)",
            "(?--i)a",
            "(?i-s-m)a",
            "(?^i)a",
            "a(?d)*",
            "\\x4(?d)1",
            "a(?u)+",
        ] {
            assert!(compile(refused).is_err(), "{refused}");
        }
        for taken in [
            "(?<id>\\d+)\\k<id>",
            "(?<=a)b(?<!c)",
            "[(?P<x>)]",
            "^/api/(?<rest>.*)$",
            "\\Q\\K\\E",
            "(?x)^/api$ # \\K",
            "(?x:a # \\K\n)b",
            "\\x41\\p{L}\\Aa\\b\\z",
            "[\\x41\\p{L}\\d\\cA]",
            "(?d)^a$",
            "(?)a",
            "(?-)a",
            "(?i-)a",
            "(?iu)a",
            "(?U)\\w",
            "(?dmsux-iUc:a)",
            "(?ii)a",
        ] {
            assert!(compile(taken).is_ok(), "{taken}");
        }
        // Outside the group its `x` was set in, `#` is a character again
        assert!(compile("(?x:a)# \\K").is_err());
        assert!(compile("^\\cA\\c?$").unwrap().is_match("\u{1}\u{7F}").unwrap());
        // A flag group the engine has no flag for still keeps the tokens around it apart
        let regex = compile("^(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)\\1(?d)0$").unwrap();
        assert!(regex.is_match("abcdefghija0").unwrap());
        assert!(compile("^(?x)a (?u) b$").unwrap().is_match("ab").unwrap());
        // A comment inside a class
        let regex = compile("^(?x)[a# \\K\n]$").unwrap();
        assert!(regex.is_match("a").unwrap() && !regex.is_match("#").unwrap());
        let regex = compile("^(?x)[a ]$").unwrap();
        assert!(!regex.is_match(" ").unwrap());
        assert!(compile("(a)?(?(1)b|c)").is_err());
    }

    #[test]
    fn quoted_text_is_matched_as_written() {
        let regex = compile("^/a\\Q.(b) [c]#\\Ez$").unwrap();
        assert!(regex.is_match("/a.(b) [c]#z").unwrap());
        assert!(!regex.is_match("/aX(b) [c]#z").unwrap());
        let regex = compile("(?x) ^/a \\Q b\\E $").unwrap();
        assert!(regex.is_match("/a b").unwrap());
        let regex = compile("^[\\Q-]\\E]+$").unwrap();
        assert!(regex.is_match("-]-").unwrap());
        let regex = compile("^\\Q.*").unwrap();
        assert!(regex.is_match(".*").unwrap() && !regex.is_match("ab").unwrap());
    }
}
