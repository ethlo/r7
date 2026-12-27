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

/// How often one match may backtrack before it is given up on. A pattern without look-around and
/// back-references never does: it runs in time linear in its input. For the others this is a few
/// milliseconds, which every request on the same worker waits for, and several times what one that
/// is not super-linear takes on the largest header.
const BACKTRACK_LIMIT: usize = 250_000;

fn build(pattern: &str) -> Result<fancy_regex::Regex, String> {
    fancy_regex::RegexBuilder::new(pattern)
        .backtrack_limit(BACKTRACK_LIMIT)
        .build()
        .map_err(|e| e.to_string())
}

/// The compiled pattern, or the engine's description of why it is refused.
pub fn compile(expression: &str) -> Result<fancy_regex::Regex, String> {
    let (translated, _) = for_the_engine(expression)?;
    let regex = build(&translated)?;
    // Java refuses a group name used twice; the engine takes the last
    let mut names = std::collections::HashSet::new();
    if let Some(name) = regex.capture_names().flatten().find(|name| !names.insert(*name)) {
        return Err(format!("Named capturing group <{name}> is already defined"));
    }
    Ok(regex)
}

/// The pattern for Java's `Matcher.matches()`: it must take the whole input. A `#` comment still
/// open at the end of the pattern is closed first, so the anchor after it stays syntax.
pub fn whole_input(expression: &str) -> Result<fancy_regex::Regex, String> {
    compile(expression)?;
    let (translated, comment_open) = for_the_engine(expression)?;
    let close = if comment_open { "\n" } else { "" };
    build(&format!("\\A(?:{translated}{close})\\z"))
}

/// The inline flags `java.util.regex` reads, and the `-` that turns the ones after it off.
const JAVA_FLAGS: &str = "Ucdimsux-";

/// Whether `java.util.regex` reads `\` then `letter` as an escape, inside a character class or
/// outside one. It refuses every other letter, where the engine may read some (`\K`, `\g`, `\O`).
fn java_escape(letter: char, in_class: bool) -> bool {
    const ANYWHERE: &str = "DHNPQSVWacdefhnprstuvwx";
    const OUTSIDE_ONLY: &str = "ABGRXZbkz";
    ANYWHERE.contains(letter) || (!in_class && OUTSIDE_ONLY.contains(letter))
}

/// What Java's `x` flag skips as blank: ASCII white space only.
fn java_blank(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\u{B}' | '\u{C}' | '\r')
}

/// Where Java ends a `#` comment: at `\n` with `d` on, else at any line terminator.
fn line_end(c: char, unix_lines: bool) -> bool {
    c == '\n' || (!unix_lines && matches!(c, '\r' | '\u{85}' | '\u{2028}' | '\u{2029}'))
}

/// What Java's `\h` and `\v` match, inside a class. The engine reads them as a hexadecimal digit and
/// a vertical tab.
const HORIZONTAL: &str = r"\t \xA0\x{1680}\x{180E}\x{2000}-\x{200A}\x{202F}\x{205F}\x{3000}";
const VERTICAL: &str = r"\n\x0B\f\r\x85\x{2028}\x{2029}";

/// What Java's `.` leaves out unless `s` is on, or `d`, which leaves the line feed alone.
const LINE_TERMINATORS: &str = r"\n\r\x85\x{2028}\x{2029}";

/// The class Java means by a name in `\p{...}`, where the engine means another by it or knows none.
/// The POSIX names are ASCII unless `U` is on.
fn property(name: &str, unicode: bool) -> Option<&'static str> {
    Some(match (name, unicode) {
        ("Lower", false) => "[a-z]",
        ("Upper", false) => "[A-Z]",
        ("Alpha", false) => "[A-Za-z]",
        ("Digit", false) => "[0-9]",
        ("Alnum", false) => "[0-9A-Za-z]",
        ("Punct", false) => "[[:punct:]]",
        ("Graph", false) => "[!-~]",
        ("Print", false) => "[ -~]",
        ("Blank", false) => r"[ \t]",
        ("Cntrl", false) => r"[\x00-\x1F\x7F]",
        ("XDigit", false) => "[0-9A-Fa-f]",
        ("Space", false) => r"[ \t-\r]",
        ("Alnum", true) => r"[\p{Alphabetic}\p{Nd}]",
        ("Blank", true) => r"[\p{Zs}\t]",
        ("XDigit", true) => r"[\p{Nd}\p{Hex_Digit}]",
        ("Graph", true) => r"[^\p{White_Space}\p{Cc}\p{Cn}]",
        ("Print", true) => r"[[^\p{White_Space}\p{Cc}\p{Cn}]\p{Zs}]",
        ("L1", _) => r"[\x00-\xFF]",
        ("LD", _) => r"[\p{L}\p{Nd}]",
        ("all", _) => r"[\x00-\x{10FFFF}]",
        _ => return None,
    })
}

/// The two hyphens at `at` inside a class: a range up to a hyphen, as in `[+--]`, or, where the class
/// begins, one from it, as in `[--9]`.
fn two_hyphens(chars: &[char], at: usize) -> Result<&'static str, String> {
    let before = |n: usize| at.checked_sub(n).map_or('[', |i| chars[i]);
    let opens = |n: usize| before(n) == '[' && before(n + 1) != '\\';
    let begins = opens(1) || (before(1) == '^' && opens(2));
    let operand = !matches!(before(1), '[' | ']' | '^' | '&' | '-')
        && before(2) != '-'
        && !(before(2) == '\\' && before(1).is_alphanumeric());
    match chars.get(at + 2) {
        Some(']') if begins => Ok("\\-\\-"),
        Some(next) if begins && !matches!(next, '-' | '[') => Ok("\\--"),
        _ if operand => Ok("-\\-"),
        _ => Err(format!(
            "two hyphens in a character class near index {at}; write \\- for each that is one"
        )),
    }
}

/// Whether what follows a class's `[` is `:alpha:]` or the like.
fn is_posix_class(rest: &[char]) -> bool {
    let name = &rest[1..];
    let letters = name
        .iter()
        .take_while(|c| c.is_ascii_alphabetic() || **c == '^')
        .count();
    letters > 0 && name.get(letters) == Some(&':') && name.get(letters + 1) == Some(&']')
}

/// The flags that change how r7 reads the rest of a pattern.
#[derive(Clone, Copy, Default)]
struct Flags {
    /// `x`: blanks and `#` comments are not part of it
    comments: bool,
    /// `d`: only `\n` ends a line
    unix_lines: bool,
    /// `s`: `.` matches line ends too
    dot_all: bool,
}

/// The pattern as the engine reads it, or Java's refusal. Java's `\Q...\E` quoting, which the
/// engine lacks, becomes escaped literals. Refused, as Java refuses them, are syntax the engine
/// reads and `java.util.regex` does not: Python's `(?P<name>...)`, `(?P=name)` and `(?P>name)`,
/// a group name that is not a Latin letter then Latin letters and digits (no `_`), and an escaped
/// letter Java does not know (`\K`, `\g`, `\O`). A
/// pattern Java refuses must be refused here too, or a config that starts on one gateway fails
/// on the other. Quoted text, and a comment while the `x` flag is on, are never read as syntax.
fn for_the_engine(expression: &str) -> Result<(String, bool), String> {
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
    // Whether a `U` flag appears anywhere: then classes are Unicode for the whole pattern, a
    // simplification of Java, where the flag holds from where it is set
    let unicode_classes = expression.match_indices("(?").any(|(at, _)| {
        expression[at + 2..]
            .chars()
            .take_while(|c| c.is_ascii_alphabetic() || *c == '-')
            .any(|c| c == 'U')
    });
    // The flags in force, and what they were outside each open group
    let mut flags = Flags::default();
    let mut outer: Vec<Flags> = Vec::new();
    // Java's `peekPastWhitespace`: from `j`, past blanks and `#` comments while comments are on
    let past_blanks = |mut j: usize, flags: Flags| -> usize {
        while flags.comments && j < chars.len() {
            if java_blank(chars[j]) {
                j += 1;
            } else if chars[j] == '#' {
                j = (j..chars.len())
                    .find(|&k| line_end(chars[k], flags.unix_lines))
                    .unwrap_or(chars.len());
            } else {
                break;
            }
        }
        j
    };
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
                Some(&next) if !unicode_classes && "dDwWsS".contains(next) => {
                    // Java's `\d`, `\w` and `\s` are ASCII unless `U` is on; the engine's are Unicode
                    let class = match next {
                        'd' => "[:digit:]",
                        'D' => "[:^digit:]",
                        'w' => "[:word:]",
                        'W' => "[:^word:]",
                        's' => "[:space:]",
                        _ => "[:^space:]",
                    };
                    if class_depth > 0 {
                        out.push_str(class);
                    } else {
                        out.push('[');
                        out.push_str(class);
                        out.push(']');
                    }
                    i += 2;
                    continue;
                }
                Some(&next @ ('h' | 'H' | 'v' | 'V')) => {
                    let not = if next.is_ascii_uppercase() { "^" } else { "" };
                    let of = if next.eq_ignore_ascii_case(&'h') {
                        HORIZONTAL
                    } else {
                        VERTICAL
                    };
                    out.push_str(&format!("[{not}{of}]"));
                    i += 2;
                    continue;
                }
                Some(&next @ ('p' | 'P')) if chars.get(i + 2) == Some(&'{') => {
                    let name: String = chars[i + 3..].iter().take_while(|c| **c != '}').collect();
                    if let Some(class) = property(&name, unicode_classes) {
                        out.push_str(&if next == 'P' {
                            format!("[^{class}]")
                        } else {
                            class.to_owned()
                        });
                        i += 4 + name.chars().count();
                        continue;
                    }
                    out.push(c);
                    out.push(next);
                    i += 2;
                    continue;
                }
                // Java's octal: up to three digits, and no more than 0377
                Some('0') => {
                    let digits = chars[i + 2..].iter().take(3).take_while(|c| c.is_digit(8)).count();
                    let digits = if digits == 3 && chars[i + 2] > '3' { 2 } else { digits };
                    let octal: String = chars[i + 2..i + 2 + digits].iter().collect();
                    let code = u32::from_str_radix(&octal, 8)
                        .map_err(|_| format!("Illegal octal escape sequence near index {}", i + 2))?;
                    out.push_str(&format!("\\x{{{code:X}}}"));
                    i += 2 + digits;
                    continue;
                }
                // A word's start and end to the engine
                Some(&next @ ('<' | '>')) => {
                    out.push(next);
                    i += 2;
                    continue;
                }
                // Not a line feed to the engine, a character by its name to Java
                Some('N') => return Err(format!("\\N is not supported near index {i}")),
                Some(&next) => {
                    out.push(c);
                    out.push(next);
                    i += 2;
                    continue;
                }
                None => {}
            },
            // Java reads a comment inside a class too. It ends at a line end, which stays: a
            // blank, or a character in its own right
            '#' if flags.comments => {
                i = (i..chars.len())
                    .find(|&j| line_end(chars[j], flags.unix_lines))
                    .unwrap_or(chars.len());
                continue;
            }
            // Left out: the engine keeps `#` and blanks inside a class as characters
            c if flags.comments && class_depth > 0 && java_blank(c) => {
                i += 1;
                continue;
            }
            // Java skips only ASCII blanks; the engine would skip these too
            c if flags.comments && c.is_whitespace() && !java_blank(c) => {
                out.push_str(&format!("\\x{{{:X}}}", u32::from(c)));
                i += 1;
                continue;
            }
            '.' if class_depth == 0 && !flags.dot_all && !flags.unix_lines => {
                out.push_str(&format!("[^{LINE_TERMINATORS}]"));
                i += 1;
                continue;
            }
            // `--` and `~~` between two sets, and `[:alpha:]` in one, are syntax to the engine and
            // characters to Java, which nobody who writes the last means
            '-' if class_depth > 0 && chars.get(i + 1) == Some(&'-') => {
                out.push_str(two_hyphens(&chars, i)?);
                i += 2;
                continue;
            }
            '~' if class_depth > 0 => out.push('\\'),
            ':' if class_depth > 1 && chars[i - 1] == '[' && is_posix_class(&chars[i..]) => {
                return Err(format!(
                    "a class in brackets and colons near index {i}; write \\p{{Alpha}} for [:alpha:]"
                ));
            }
            '[' => class_depth += 1,
            ']' if class_depth > 0 => class_depth -= 1,
            '(' if class_depth == 0 => {
                // With comments on, Java reads `( ?i)` as `(?i)`
                let question = past_blanks(i + 1, flags);
                if chars.get(question) == Some(&'?') {
                    let k = question + 1;
                    match chars.get(k) {
                        Some('$' | '@') => return Err(format!("Unknown group type near index {k}")),
                        Some('<')
                            if !matches!(chars.get(k + 1), Some('=' | '!')) && !name_at(k + 1).is_some_and(name_ok) =>
                        {
                            return Err(format!(
                                "capturing group name does not start with a Latin letter near index {}",
                                k + 1
                            ));
                        }
                        Some(':' | '=' | '!' | '>' | '<') => {
                            outer.push(flags);
                            out.push_str("(?");
                            i = k;
                            continue;
                        }
                        _ => {}
                    }
                    // Inline flags, Java's `addFlag`: `(?x)` holds to the end of the group it is
                    // in, `(?x:...)` inside. Once `x` is on, blanks and comments between the
                    // flags are skipped, from the flag that turns it on
                    let mut now = flags;
                    let (mut on, mut off) = (String::new(), String::new());
                    let mut negative = false;
                    let mut j = past_blanks(k, now);
                    let end = loop {
                        match chars.get(j) {
                            Some(&end @ (')' | ':')) => break end,
                            Some('-') if !negative => negative = true,
                            Some(&f) if f != '-' && JAVA_FLAGS.contains(f) => {
                                if negative {
                                    off.push(f)
                                } else {
                                    on.push(f)
                                }
                                match f {
                                    'x' => now.comments = !negative,
                                    'd' => now.unix_lines = !negative,
                                    's' => now.dot_all = !negative,
                                    _ => {}
                                }
                            }
                            // Any other character, a second `-`, or the end
                            _ => return Err(format!("Unknown inline modifier near index {j}")),
                        }
                        j = past_blanks(j + 1, now);
                    };
                    if end == ':' {
                        outer.push(flags);
                    }
                    flags = now;
                    // The engine reads `i`, `m`, `s` and `x` as Java does. `d` (only `\n` ends a
                    // line) is the engine's way already; `u` and `U` (Unicode case and classes)
                    // and `c` (canonical equivalence) have no engine flag and are left out.
                    let kept = |set: &str| -> String { set.chars().filter(|f| "imsx".contains(*f)).collect() };
                    let (on, off) = (kept(&on), kept(&off));
                    let mut set = on;
                    if !off.is_empty() {
                        set.push('-');
                        set.push_str(&off);
                    }
                    if end == ':' {
                        out.push_str(&format!("(?{set}:"));
                    } else if set.is_empty() {
                        // Still a group to the engine, so the tokens on either side stay apart
                        // (`\1(?d)0` is not `\10`) and a quantifier after it is refused as Java
                        // refuses it: a flag the group sets already
                        out.push_str(if now.comments { "(?x)" } else { "(?-x)" });
                    } else {
                        out.push_str(&format!("(?{set})"));
                    }
                    i = j + 1;
                    continue;
                }
                outer.push(flags);
            }
            ')' if class_depth == 0 => {
                if let Some(was) = outer.pop() {
                    flags = was;
                }
            }
            _ => {}
        }
        out.push(c);
        i += 1;
    }
    Ok((out, flags.comments))
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn whole_input_matches_as_java_matches() {
        let m = |p: &str, input: &str| whole_input(p).unwrap().is_match(input).unwrap();
        assert!(m("a|ab", "ab"));
        assert!(!m("a", "ab"));
        assert!(m("\\d+", "123"));
        assert!(!m("\\d+", "\u{661}\u{662}"));
        assert!(m("(?U)\\d+", "\u{661}\u{662}"));
        assert!(m("[\\d_]+", "1_2"));
        assert!(!m("\\w+", "\u{e6}"));
        assert!(m("\\S+\\s\\W", "a\t!"));
        assert!(m("(?x) a b # comment", "ab"));
        assert!(m("(?i)abc", "ABC"));
        assert!(m("(a)\\1", "aa"));
    }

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

    /// What Java's `Pattern.compile` says of each, from a probe on JDK 27.
    #[test]
    fn flag_lists_are_read_as_java_reads_them() {
        let unknown = |at: usize| Err::<(), String>(format!("Unknown inline modifier near index {at}"));
        for (pattern, java) in [
            ("(?x d:a)", Ok(())),
            ("(?x)(?d i)a", Ok(())),
            ("(?x)(? i)a", Ok(())),
            ("(?d x)a", unknown(3)),
            ("(?x-x d)a", unknown(5)),
            ("(?x#c\nd)a", Ok(())),
            ("(?x\ti)a", Ok(())),
            ("(?x d -i:a)", Ok(())),
            ("(?x- i)a", Ok(())),
            ("(?x)(?-x d)a", unknown(8)),
            ("(?x d", unknown(5)),
            ("(?x #c)a", unknown(8)),
            ("(?x)(?#c)a", unknown(10)),
            ("(?#c)a", unknown(2)),
            ("(?x)( ?i)a", Ok(())),
            ("(?x d\n:a)", Ok(())),
            ("(?x z)a", unknown(4)),
            ("(?x d- -i)a", unknown(7)),
            ("(?x-  i)a", Ok(())),
            ("(?i", unknown(3)),
            ("(?P<id>a)", unknown(2)),
            ("(?$a)", Err("Unknown group type near index 2".to_owned())),
            ("(?@a)", Err("Unknown group type near index 2".to_owned())),
            ("(?x)(? =a)", unknown(7)),
        ] {
            assert_eq!(for_the_engine(pattern).map(|_| ()), java, "{pattern:?}");
        }
    }

    /// Java ends a comment at any line terminator unless `d` is on, and skips only ASCII blanks.
    #[test]
    fn comments_end_where_java_ends_them() {
        assert!(compile("(?x)a#c\rb(").is_err());
        assert!(compile("(?xd)a#c\rb(").is_ok());
        assert!(compile("(?x)(?d)#c\r(").is_ok());
        assert!(compile("(?x)(?-d)#c\r(").is_err());
        assert!(compile("a(?x: #c\n)b(").is_err());
        assert!(compile("(?x)[a#c\r]").is_ok());
        for pattern in ["^(?x)a#c\u{2028}b$", "^(?x)a\u{2028}b$"] {
            let regex = compile(pattern).unwrap();
            assert!(
                regex.is_match("a\u{2028}b").unwrap() && !regex.is_match("ab").unwrap(),
                "{pattern:?}"
            );
        }
        let regex = compile("^(?x)a\u{A0}b$").unwrap();
        assert!(regex.is_match("a\u{A0}b").unwrap() && !regex.is_match("ab").unwrap());
        let regex = compile("^(?x)( ?:a)( ?=b)b$").unwrap();
        assert!(regex.is_match("ab").unwrap());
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
