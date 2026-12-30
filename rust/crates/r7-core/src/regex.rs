//! Regular expressions in config, in the syntax of `fancy-regex`: that of Rust's `regex` crate, with
//! look-around, back-references and atomic groups. `\d`, `\w` and `\s` are ASCII here, where the
//! engine's are Unicode: a pattern often says what may pass. One that does not compile is refused at
//! startup.

use r7_config::validation::Validation;

/// The text that comes before the engine's own description of why a pattern is refused.
pub const INVALID: &str = "is not a valid regular expression: ";

/// Reports a pattern that is missing, blank or does not compile.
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

/// How often one match may backtrack before it is given up on. A pattern without look-around,
/// back-references and atomic groups never does: it runs in time linear in its input. For the others
/// this caps the work, not the time (a few milliseconds where it was measured), which every request on
/// the same worker waits for. It is several times what one that is not super-linear needs on the
/// largest header.
const BACKTRACK_LIMIT: usize = 250_000;

/// The most bytes one part of a compiled pattern may take: the engine's own default, which it
/// leaves out for a look-behind of no fixed length.
const SIZE_LIMIT: usize = 10 << 20;

fn build(pattern: &str) -> Result<fancy_regex::Regex, String> {
    fancy_regex::RegexBuilder::new(pattern)
        .backtrack_limit(BACKTRACK_LIMIT)
        .delegate_size_limit(SIZE_LIMIT)
        .build()
        .map_err(|e| e.to_string())
}

/// The compiled pattern, or why it is refused.
pub fn compile(expression: &str) -> Result<fancy_regex::Regex, String> {
    let parsed = fancy_regex::Expr::parse_tree(expression).map_err(|e| e.to_string())?;
    // A call can be to the whole pattern, which is not what was written once it is anchored. Refused
    // before anything is built: that can take time exponential in the calls a group makes to itself
    if parsed.contains_subroutines {
        return Err("a call to a group, as `\\g<1>` or `(?P>name)`, is not supported".to_owned());
    }
    let regex = build(&with_ascii_classes(expression)?)?;
    // The engine takes the last of a group name used twice, and a template would not say which
    let mut names = std::collections::HashSet::new();
    if let Some(name) = regex.capture_names().flatten().find(|name| !names.insert(*name)) {
        return Err(format!("Named capturing group <{name}> is already defined"));
    }
    Ok(regex)
}

/// The pattern that has to take the whole input, or why it is refused.
pub fn whole_input(expression: &str) -> Result<fancy_regex::Regex, String> {
    // By itself, or `a)|(b` would compile between the anchors
    compile(expression)?;
    let pattern = with_ascii_classes(expression)?;
    // With `(?x)`, a comment may be open at the end and take the last anchor with it: a line feed
    // ends it
    build(&format!("\\A(?:{pattern})\\z")).or_else(|why| build(&format!("\\A(?:{pattern}\n)\\z")).map_err(|_| why))
}

/// `expression` with `\d`, `\w` and `\s`, and what they leave out, as classes of ASCII characters: in
/// brackets, which mean the same inside another class.
fn with_ascii_classes(expression: &str) -> Result<String, String> {
    let ascii = rewritten(expression, |letter| {
        Some(match letter {
            'd' => "[0-9]",
            'D' => "[^0-9]",
            'w' => "[0-9A-Za-z_]",
            'W' => "[^0-9A-Za-z_]",
            's' => r"[\t-\r\x20]",
            'S' => r"[^\t-\r\x20]",
            _ => return None,
        })
    });
    if ascii != expression {
        // The engine refuses `[A-\d]`, but would read `[A-[0-9]]` as a range up to `[`: it is asked with
        // another class first, one that takes little room
        build(&rewritten(expression, |letter| {
            "dDwWsS".contains(letter).then_some(r"\p{Zl}")
        }))?;
    }
    Ok(ascii)
}

/// `expression` with what `replaced` gives for the letter of an escape in place of the escape.
fn rewritten(expression: &str, replaced: impl Fn(char) -> Option<&'static str>) -> String {
    let mut out = String::with_capacity(expression.len());
    let mut chars = expression.chars();
    while let Some(c) = chars.next() {
        let letter = if c == '\\' { chars.next() } else { None };
        match letter.and_then(&replaced) {
            Some(class) => out.push_str(class),
            None => {
                out.push(c);
                out.extend(letter);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn whole(pattern: &str, input: &str) -> bool {
        let regex = whole_input(pattern).unwrap_or_else(|why| panic!("{pattern}: {why}"));
        regex.is_match(input).expect("within the limit")
    }

    #[test]
    fn a_match_that_backtracks_without_end_is_given_up_on() {
        let matched = |pattern: &str, input: &str| whole_input(pattern).expect("a pattern").is_match(input);
        let long = "a".repeat(60_000);
        assert!(matched("(?:(?=a)a+)+b", &long).is_err());
        // Linear, whatever it looks like
        assert_eq!(matched("(a+)+b", &long).ok(), Some(false));
        // Look-around and a back-reference that are not super-linear have room
        let pairs = "ab".repeat(30_000);
        assert_eq!(matched("(?!/admin)(?:(?!--).)*", &pairs).ok(), Some(true));
        assert_eq!(matched("(ab)(?:\\1)*", &pairs).ok(), Some(true));
    }

    #[test]
    fn the_whole_input_has_to_match() {
        assert!(whole("a|ab", "ab"));
        assert!(!whole("a", "ab"));
        assert!(!whole("a", "a\n"));
        assert!(whole("(?i)abc", "ABC"));
        assert!(whole("(a)\\1", "aa"));
        assert!(whole("(?x) a b # comment", "ab"));
        assert!(!whole("(?x) a b # comment", "abc"));
        assert!(whole_input("a)|(?:b").is_err());
    }

    #[test]
    fn the_short_classes_are_ascii() {
        assert!(whole("\\d+", "0123456789"));
        assert!(!whole("\\d", "\u{661}") && whole("\\D", "\u{661}") && whole("\\p{Nd}", "\u{661}"));
        assert!(whole("\\w+", "aZ_0"));
        assert!(!whole("\\w", "å") && whole("\\W", "å") && whole("\\p{L}", "å"));
        assert!(whole("\\s+", " \t\n\u{B}\u{C}\r"));
        assert!(!whole("\\s", "\u{A0}") && whole("\\S", "\u{A0}"));
        // In a class, after an escaped backslash, and where blanks are skipped
        assert!(whole("[\\d_-]+", "1_-") && !whole("[\\d_]", "\u{661}"));
        assert!(whole("[^\\s\\d]+", "åb") && !whole("[^\\D]", "å"));
        assert!(whole("[]\\w]+", "]a") && whole("[\\w&&[^\\d]]+", "ab") && !whole("[\\w&&[^\\d]]+", "a1"));
        assert!(whole("\\\\d", "\\d"));
        assert!(whole("(?x) \\s \\d", " 1"));
        assert!(whole("\\d{4}-\\d{2}", "2026-12") && whole("[a-]\\d", "-1"));
        assert!(whole("[-\\d]+", "1-") && whole("[^-\\w]", "å") && !whole("[^-\\w]", "-"));
        assert!(whole("[\\w--\\d]", "a") && !whole("[\\w--\\d]", "1") && whole("[a-c-\\d]+", "b-1"));
        assert!(whole("(?x)# [\n a-\\d", "a-1") && !whole("(?x)# [\n a-\\d", "a-\u{661}"));
        for range in [
            "[a-\\d]",
            "[A-\\d]",
            "[\\d-a]",
            "[\\d-\\d]",
            "[\\S-a]",
            "(?x)[A- \\d]",
            "(?x)[A-# comment\n\\d]",
        ] {
            assert!(compile(range).is_err(), "{range}");
        }
    }

    #[test]
    fn a_pattern_too_large_to_build_is_refused_before_it_is_built() {
        for large in [
            "[".repeat(100_000).as_str(),
            &format!("[a{}]", "&&a".repeat(100_000)),
            "(?<=(a|b{4000000000}))c",
            "(?<=(a|(?:b{60000}){60000}))c",
            "(?:b{60000}){60000}",
        ] {
            assert!(compile(large).is_err(), "{}", &large[..20]);
        }
        assert!(compile("(?<=(a|b{65535}))c").is_ok());
    }

    #[test]
    fn a_group_is_not_called() {
        for call in [
            "a(?:\\g<0>)?b",
            "a(?P>0)?b",
            "(?<n>a)(?P>n)",
            "(a)\\g1",
            "(a)\\g<-1>",
            "(?x)a # b\n(?P>0)?",
            // Takes far longer than a test may to build
            "(?<x>\\w\\g<x>?\\g<x>?\\g<x>?\\g<x>?\\g<x>?)",
        ] {
            assert!(compile(call).is_err_and(|why| why.contains("not supported")), "{call}");
        }
        // The same characters where they call nothing
        assert!(whole("\\\\g", "\\g") && whole("[(?P>0)]", "P"));
        assert!(whole("(?x)a # \\g<0> (?P>0)", "a") && whole("(?x)a # \\g", "a"));
    }

    #[test]
    fn a_name_is_one_groups() {
        assert!(compile("(?<user_id>a)(?P<other>b)\\k<user_id>").is_ok());
        assert!(compile("(?<a>x)|(?<a>y)").is_err());
    }
}
