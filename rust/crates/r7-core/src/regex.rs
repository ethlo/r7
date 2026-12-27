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

/// Whether `java.util.regex` reads `\` then `letter` as an escape outside a class. It refuses every
/// other letter, where the engine may read some (`\K`, `\g`, `\O`).
fn java_escape(letter: char) -> bool {
    "DHNPSVWacdefhnprstuvwxABGRXZbkz".contains(letter)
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

/// Java's `peekPastWhitespace`: from `at`, past blanks and `#` comments while comments are on.
fn past_blanks(chars: &[char], mut at: usize, flags: Flags) -> usize {
    while flags.comments && at < chars.len() {
        if java_blank(chars[at]) {
            at += 1;
        } else if chars[at] == '#' {
            at = comment_end(chars, at, flags);
        } else {
            break;
        }
    }
    at
}

/// Where the `#` comment at `at` ends: at a line end, which is a blank or a character in its own
/// right, or with the pattern.
fn comment_end(chars: &[char], at: usize, flags: Flags) -> usize {
    (at..chars.len())
        .find(|&k| line_end(chars[k], flags.unix_lines))
        .unwrap_or(chars.len())
}

/// Java's `RemoveQEQuoting`: `\Q...\E`, which the engine lacks, as escaped literals.
fn without_quotes(expression: &str) -> Vec<char> {
    let mut out = Vec::with_capacity(expression.len());
    let mut chars = expression.chars().peekable();
    let mut quoted = false;
    while let Some(c) = chars.next() {
        match (quoted, c) {
            (true, '\\') if chars.next_if_eq(&'E').is_some() => quoted = false,
            // A digit must not join an escape before the quote, as in `\1\Q0\E`
            (true, '0'..='9') => out.extend(['\\', 'x', '3', c]),
            (true, c) if c.is_ascii() && !c.is_ascii_alphabetic() => out.extend(['\\', c]),
            (false, '\\') if chars.next_if_eq(&'Q').is_some() => quoted = true,
            (false, '\\') => {
                out.push(c);
                out.extend(chars.next());
            }
            (_, c) => out.push(c),
        }
    }
    out
}

/// A character so that it is one to the engine, wherever it stands.
fn literal(code: u32) -> String {
    match char::from_u32(code) {
        Some(c) if c.is_ascii_alphanumeric() => c.to_string(),
        _ => format!("\\x{{{code:X}}}"),
    }
}

/// What an escape stands for.
enum Escaped {
    Character(u32),
    /// A set of them, as the engine reads it inside a class
    Set(String),
}

/// The escape whose `\` is at `at`, where it means the same inside a class and outside one, and
/// what is after it. `None` for any other.
fn escape(chars: &[char], at: usize, unicode: bool) -> Result<Option<(Escaped, usize)>, String> {
    let Some(&letter) = chars.get(at + 1) else {
        return Err(format!("Unexpected internal error near index {}", at + 1));
    };
    let after = at + 2;
    let hexadecimal = |from: usize, to: usize| -> Option<u32> {
        let digits: String = chars.get(from..to)?.iter().collect();
        let all = digits.chars().all(|c| c.is_ascii_hexdigit());
        u32::from_str_radix(&digits, 16).ok().filter(|_| all)
    };
    let character = |code: u32, end: usize| Ok(Some((Escaped::Character(code), end)));
    let set = |set: String, end: usize| Ok(Some((Escaped::Set(set), end)));
    match letter {
        'a' => character(0x07, after),
        'e' => character(0x1B, after),
        'f' => character(0x0C, after),
        'n' => character(0x0A, after),
        'r' => character(0x0D, after),
        't' => character(0x09, after),
        // The next character with bit 6 flipped
        'c' => match chars.get(after) {
            Some(&c) => character(u32::from(c) ^ 64, after + 1),
            None => Err(format!("Illegal control escape sequence near index {after}")),
        },
        // Up to three digits, and no more than 0377
        '0' => {
            let digits = chars[after..].iter().take(3).take_while(|c| c.is_digit(8)).count();
            let digits = if digits == 3 && chars[after] > '3' { 2 } else { digits };
            let octal: String = chars[after..after + digits].iter().collect();
            let code = u32::from_str_radix(&octal, 8)
                .map_err(|_| format!("Illegal octal escape sequence near index {after}"))?;
            character(code, after + digits)
        }
        'x' => {
            let (code, end) = if chars.get(after) == Some(&'{') {
                let close = chars[after..].iter().position(|c| *c == '}').map(|n| after + n);
                (
                    close.and_then(|close| hexadecimal(after + 1, close)),
                    close.map_or(0, |c| c + 1),
                )
            } else {
                (hexadecimal(after, after + 2), after + 2)
            };
            match code.filter(|code| *code <= 0x10_FFFF) {
                Some(code) => character(code, end),
                None => Err(format!("Illegal hexadecimal escape sequence near index {after}")),
            }
        }
        'u' => {
            let Some(code) = hexadecimal(after, after + 4) else {
                return Err(format!("Illegal Unicode escape sequence near index {after}"));
            };
            let end = after + 4;
            // Two for a character beyond U+FFFF
            if (0xD800..0xDC00).contains(&code)
                && chars.get(end..end + 2) == Some(&['\\', 'u'])
                && let Some(low @ 0xDC00..0xE000) = hexadecimal(end + 2, end + 6)
            {
                return character(0x1_0000 + ((code - 0xD800) << 10) + (low - 0xDC00), end + 6);
            }
            character(code, end)
        }
        // Java's `\d`, `\w` and `\s` are ASCII unless `U` is on; the engine's are Unicode
        'd' | 'D' | 'w' | 'W' | 's' | 'S' if unicode => set(format!("\\{letter}"), after),
        'd' => set("[:digit:]".to_owned(), after),
        'D' => set("[:^digit:]".to_owned(), after),
        'w' => set("[:word:]".to_owned(), after),
        'W' => set("[:^word:]".to_owned(), after),
        's' => set("[:space:]".to_owned(), after),
        'S' => set("[:^space:]".to_owned(), after),
        'h' => set(format!("[{HORIZONTAL}]"), after),
        'H' => set(format!("[^{HORIZONTAL}]"), after),
        'v' => set(format!("[{VERTICAL}]"), after),
        'V' => set(format!("[^{VERTICAL}]"), after),
        'p' | 'P' => {
            let (name, end) = if chars.get(after) == Some(&'{') {
                let Some(length) = chars[after..].iter().position(|c| *c == '}') else {
                    return Err(format!("Unclosed character family near index {after}"));
                };
                (chars[after + 1..after + length].iter().collect(), after + length + 1)
            } else {
                (chars.get(after).map(char::to_string).unwrap_or_default(), after + 1)
            };
            // `^` in one is the engine's own way to turn it around
            if name.is_empty() || name.contains('^') {
                return Err(format!("Unknown character property name {{{name}}} near index {after}"));
            }
            let not = letter == 'P';
            match property(&name, unicode) {
                Some(class) if not => set(format!("[^{class}]"), end),
                Some(class) => set(class.to_owned(), end),
                None => set(format!("\\{letter}{{{name}}}"), end),
            }
        }
        // Not a line feed, as to the engine, but a character by its name
        'N' => Err(format!("\\N is not supported near index {at}")),
        c if c.is_ascii_alphanumeric() => Ok(None),
        c => character(u32::from(c), after),
    }
}

/// Reads a character class as `Pattern.clazz` does and writes it so that the engine cannot read it
/// in another way: every character escaped, every set in brackets. What Java has no syntax for
/// (`--`, `~~`, `[:alpha:]`) is characters.
struct Class<'a> {
    chars: &'a [char],
    flags: Flags,
    unicode: bool,
    /// The cursor
    at: usize,
}

impl Class<'_> {
    /// The character at the cursor, once it is past blanks.
    fn peek(&mut self) -> Option<char> {
        self.at = past_blanks(self.chars, self.at, self.flags);
        self.chars.get(self.at).copied()
    }

    /// From the cursor, just after the class's `[` or an `&&`, up to its `]`, which is taken if
    /// `bracketed`.
    fn read(&mut self, bracketed: bool) -> Result<String, String> {
        let mut negated = false;
        // The union of what was read
        let mut read = String::new();
        loop {
            match self.peek() {
                None => return Err(format!("Unclosed character class near index {}", self.chars.len() - 1)),
                Some('^') if self.chars[self.at - 1] == '[' && read.is_empty() => {
                    negated = true;
                    self.at += 1;
                }
                Some('[') => {
                    self.at += 1;
                    read += &self.read(true)?;
                }
                Some(']') if !read.is_empty() => {
                    if bracketed {
                        self.at += 1;
                    }
                    return Ok(format!("[{}{read}]", if negated { "^" } else { "" }));
                }
                Some('&') if self.is_intersection() => {
                    let mut right = String::new();
                    loop {
                        match self.peek() {
                            None | Some(']' | '&') => break,
                            Some('[') => {
                                self.at += 1;
                                right += &self.read(true)?;
                            }
                            Some(_) => right += &self.read(false)?,
                        }
                    }
                    read = match (read.is_empty(), right.is_empty()) {
                        (_, true) => return Err(format!("Bad class syntax near index {}", self.at)),
                        (true, false) => right,
                        (false, false) => format!("[[{read}]&&[{right}]]"),
                    };
                }
                Some(_) => read += &self.range()?,
            }
        }
    }

    /// Whether `&&` is at the cursor, which is then past it. If not, the cursor is one before what
    /// follows, as in Java: on the `&`, or on a blank after it, which leaves the `&` out.
    fn is_intersection(&mut self) -> bool {
        self.at += 1;
        if self.peek() == Some('&') {
            self.at += 1;
            return true;
        }
        self.at -= 1;
        false
    }

    /// One character, a range, or an escape that is a set.
    fn range(&mut self) -> Result<String, String> {
        self.peek();
        let hyphen_follows = self.chars.get(self.at + 2) == Some(&'-');
        let from = match self.character(hyphen_follows)? {
            Escaped::Set(set) => return Ok(set),
            Escaped::Character(from) => from,
        };
        // What is after the hyphen is seen with its blanks
        if self.peek() != Some('-') || matches!(self.chars.get(self.at + 1), Some('[' | ']')) {
            // The engine takes the escape off a colon, and `[:alpha:]` would be a set after all: as
            // a range of one it cannot be
            return Ok(match char::from_u32(from) {
                Some(':') => ":-:".to_owned(),
                _ => literal(from),
            });
        }
        self.at += 1;
        self.peek();
        match self.character(true)? {
            Escaped::Character(to) if to >= from => Ok(format!("{}-{}", literal(from), literal(to))),
            _ => Err(format!("Illegal character range near index {}", self.at)),
        }
    }

    /// What is at the cursor. In a range, `\v` is a vertical tab.
    fn character(&mut self, in_range: bool) -> Result<Escaped, String> {
        let at = self.at;
        match self.chars.get(at) {
            None => Err(format!("Unclosed character class near index {}", self.chars.len() - 1)),
            Some('\\') if in_range && self.chars.get(at + 1) == Some(&'v') => {
                self.at += 2;
                Ok(Escaped::Character(0x0B))
            }
            Some('\\') => {
                let (escaped, end) = escape(self.chars, at, self.unicode)?
                    .ok_or_else(|| format!("Illegal/unsupported escape sequence near index {}", at + 1))?;
                self.at = end;
                Ok(escaped)
            }
            Some(&c) => {
                self.at += 1;
                Ok(Escaped::Character(u32::from(c)))
            }
        }
    }
}

/// The pattern as the engine reads it, or Java's refusal. Refused, as Java refuses them, are syntax
/// the engine reads and `java.util.regex` does not: Python's `(?P<name>...)`, `(?P=name)` and
/// `(?P>name)`, a group name that is not a Latin letter then Latin letters and digits (no `_`), and
/// an escaped letter Java does not know (`\K`, `\g`, `\O`). A pattern Java refuses must be refused
/// here too, or a config that starts on one gateway fails on the other. A comment while the `x`
/// flag is on is never read as syntax.
fn for_the_engine(expression: &str) -> Result<(String, bool), String> {
    let chars = without_quotes(expression);
    let name_ok = |name: &[char]| {
        name.first().is_some_and(char::is_ascii_alphabetic) && name.iter().all(char::is_ascii_alphanumeric)
    };
    // The group name starting at `from`, up to its closing `>`
    let name_at = |from: usize| -> Option<&[char]> {
        let end = chars[from..].iter().position(|c| *c == '>')?;
        Some(&chars[from..from + end])
    };
    let mut out = String::with_capacity(expression.len());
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
    let past_blanks = |at: usize, flags: Flags| past_blanks(&chars, at, flags);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' => {
                let letter = chars.get(i + 1).copied();
                if letter.is_some_and(|letter| letter.is_ascii_alphabetic() && !java_escape(letter)) {
                    return Err(format!("Illegal/unsupported escape sequence near index {}", i + 1));
                }
                if letter == Some('k') && chars.get(i + 2) == Some(&'<') && !name_at(i + 3).is_some_and(name_ok) {
                    return Err(format!("named capturing group is missing trailing '>' near index {i}"));
                }
                match escape(&chars, i, unicode_classes)? {
                    Some((Escaped::Character(code), end)) => {
                        out.push_str(&literal(code));
                        i = end;
                    }
                    Some((Escaped::Set(set), end)) => {
                        out.push_str(&format!("[{set}]"));
                        i = end;
                    }
                    // An anchor, a reference, or `\R` and `\X`
                    None => {
                        out.push(c);
                        out.extend(letter);
                        i += 2;
                    }
                }
                continue;
            }
            // It ends at a line end, which stays: a blank, or a character in its own right
            '#' if flags.comments => {
                i = comment_end(&chars, i, flags);
                continue;
            }
            // Java skips only ASCII blanks; the engine would skip these too
            c if flags.comments && c.is_whitespace() && !java_blank(c) => {
                out.push_str(&literal(u32::from(c)));
                i += 1;
                continue;
            }
            '.' if !flags.dot_all && !flags.unix_lines => {
                out.push_str(&format!("[^{LINE_TERMINATORS}]"));
                i += 1;
                continue;
            }
            '[' => {
                let mut class = Class {
                    chars: &chars,
                    flags,
                    unicode: unicode_classes,
                    at: i + 1,
                };
                out.push_str(&class.read(true)?);
                i = class.at;
                continue;
            }
            '(' => {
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
            ')' => {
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
