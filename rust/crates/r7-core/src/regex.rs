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

/// How often one match may backtrack before it is given up on. A pattern without look-around,
/// back-references and atomic groups never does: it runs in time linear in its input. For the others
/// this caps the work, not the time (a few milliseconds where it was measured), which every request on
/// the same worker waits for. It is several times what one that is not super-linear needs on the
/// largest header.
const BACKTRACK_LIMIT: usize = 250_000;

/// How deep one class may be in others. The engine takes no more, and this reader recurses.
const CLASS_NESTING: usize = 250;

/// How often what a pattern counts may be repeated in all, a count inside another times that one.
/// The engine writes some counts out before it looks at the size of what it built.
const MAX_REPEATS: u64 = 1_000_000;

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
    /// `U`: `\d`, `\w`, `\s` and the POSIX names are Unicode and not ASCII
    unicode: bool,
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
        // Not a digit: after `\1` it would be read as part of the reference
        Some(c) if c.is_ascii_alphabetic() => c.to_string(),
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
    /// The cursor
    at: usize,
    /// How many classes are being read, one in another
    depth: usize,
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
        self.depth += 1;
        if self.depth > CLASS_NESTING {
            return Err(format!(
                "Character classes nested more than {CLASS_NESTING} levels deep"
            ));
        }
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
                    self.depth -= 1;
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
                let (escaped, end) = escape(self.chars, at, self.flags.unicode)?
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

/// The quantifier at `at`, the count it goes up to and what is after it, or why it is refused. The engine reads some that Java
/// refuses or reads in another way: a `{` that begins no count is a character to it, `{,3}` counts
/// from 0, `{2,1}` is turned around, and in `a{2}{3}` the second is text.
fn quantifier(chars: &[char], at: usize, flags: Flags) -> Result<(String, u32, usize), String> {
    let mut end = at + 1;
    let mut count = 1;
    let mut read = chars[at].to_string();
    if chars[at] == '{' {
        // Its first digit stands right after the `{`. Before any later character blanks and
        // comments are skipped where `x` is on, between two digits too
        let number = |mut at: usize, read: &mut String| -> (Option<u32>, usize) {
            let mut digits = String::new();
            while let Some(&c) = chars.get(at).filter(|c| c.is_ascii_digit()) {
                digits.push(c);
                at = past_blanks(chars, at + 1, flags);
            }
            read.push_str(&digits);
            (digits.parse().ok(), at)
        };
        let (least, after) = number(end, &mut read);
        let least = least.ok_or_else(|| format!("Illegal repetition near index {at}"))?;
        end = after;
        count = least;
        if chars.get(end) == Some(&',') {
            read.push(',');
            let from = past_blanks(chars, end + 1, flags);
            let (most, after) = number(from, &mut read);
            if after > from && most.is_none_or(|most| most < least) {
                return Err(format!("Illegal repetition range near index {from}"));
            }
            count = most.unwrap_or(least);
            end = after;
        }
        if chars.get(end) != Some(&'}') {
            return Err(format!("Unclosed counted closure near index {end}"));
        }
        read.push('}');
        end += 1;
    }
    let suffix = past_blanks(chars, end, flags);
    if let Some(&c @ ('?' | '+')) = chars.get(suffix) {
        read.push(c);
        end = suffix + 1;
    }
    let next = past_blanks(chars, end, flags);
    match chars.get(next) {
        Some(&c @ ('*' | '+' | '?' | '{')) => Err(format!("Dangling meta character '{c}' near index {next}")),
        _ => Ok((read, count, end)),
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
    // The flags in force and the repeats counted, and what both were outside each open group
    let mut flags = Flags::default();
    let mut repeats: u64 = 0;
    let mut outer: Vec<(Flags, u64)> = Vec::new();
    // What follows the last group, and the repeats in it
    let mut closed = (0, 0);
    let past_blanks = |at: usize, flags: Flags| past_blanks(&chars, at, flags);
    // Java repeats the nothing at the start of a branch; the engine reads `{2}` there as text
    let no_count_at = |at: usize, flags: Flags| -> Result<(), String> {
        let at = past_blanks(at, flags);
        match chars.get(at) {
            Some('{') => Err(format!("Dangling meta character '{{' near index {at}")),
            _ => Ok(()),
        }
    };
    no_count_at(0, flags)?;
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
                match escape(&chars, i, flags.unicode)? {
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
                    at: i + 1,
                    depth: 0,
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
                        Some(&kind @ (':' | '=' | '!' | '>' | '<')) => {
                            let end = match (kind, chars.get(k + 1)) {
                                ('<', Some('=' | '!')) => k + 2,
                                ('<', _) => k + 2 + name_at(k + 1).map_or(0, <[char]>::len),
                                _ => k + 1,
                            };
                            no_count_at(end, flags)?;
                            outer.push((flags, std::mem::take(&mut repeats)));
                            out.push_str("(?");
                            out.extend(&chars[k..end]);
                            i = end;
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
                                    'U' => now.unicode = !negative,
                                    _ => {}
                                }
                            }
                            // Any other character, a second `-`, or the end
                            _ => return Err(format!("Unknown inline modifier near index {j}")),
                        }
                        j = past_blanks(j + 1, now);
                    };
                    if end == ':' {
                        no_count_at(j + 1, now)?;
                        outer.push((flags, std::mem::take(&mut repeats)));
                    }
                    flags = now;
                    // The engine reads `i`, `m`, `s` and `x` as Java does. `d` (only `\n` ends a
                    // line) is the engine's way already, `U` is in how classes are written, and `u`
                    // (Unicode case) and `c` (canonical equivalence) have no engine flag.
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
                no_count_at(i + 1, flags)?;
                outer.push((flags, std::mem::take(&mut repeats)));
            }
            '|' => no_count_at(i + 1, flags)?,
            '*' | '+' | '?' | '{' => {
                let (quantifier, count, end) = quantifier(&chars, i, flags)?;
                // What the group before it holds is counted once already
                let inside = if closed.0 == i { closed.1 } else { 0 };
                let copies = u64::from(count).saturating_mul(inside.max(1));
                repeats = repeats.saturating_add(copies.saturating_sub(inside));
                out.push_str(&quantifier);
                i = end;
                continue;
            }
            ')' => {
                if let Some((was, before)) = outer.pop() {
                    flags = was;
                    closed = (past_blanks(i + 1, flags), repeats);
                    repeats = repeats.saturating_add(before);
                }
            }
            _ => {}
        }
        out.push(c);
        i += 1;
    }
    if repeats > MAX_REPEATS {
        return Err(format!("Repeats more than {MAX_REPEATS} times in all"));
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
    fn a_pattern_too_large_to_build_is_refused_before_it_is_built() {
        for nested in ["[".repeat(100_000), format!("[a{}]", "&&a".repeat(100_000))] {
            assert!(compile(&nested).unwrap_err().contains("nested more than"));
        }
        // One after another is not nested
        assert!(compile(&format!("[{}]", "[a]".repeat(300))).is_ok());
        for large in [
            "(?<=(a|b{22222222}))c",
            "(?<=(a|(?:b{60000}){60000}))c",
            "(?x)(?: b{60000} ) {60000}",
            "(?:(?:a{1000}b{1000}){1000}){1000}",
            "a{0,4000000000}",
            "a{600000}(b{600000})",
            "(a{600000})(b{600000})",
        ] {
            assert!(compile(large).unwrap_err().starts_with("Repeats more than"), "{large}");
        }
        // Up to the limit, with nothing counted twice
        for (pattern, over) in [
            ("(a{1000}){1000}", false),
            ("(a{1000}){1000}b{1}", true),
            ("((a{1000})){1000}", false),
        ] {
            let refused = for_the_engine(pattern).is_err();
            assert_eq!(refused, over, "{pattern}");
        }
        for fine in ["a{65535}", "(?:[a-z]{1,63}\\.){1,127}", "(a{100})b{100}(?:c{100}){2}"] {
            assert!(compile(fine).is_ok(), "{fine}");
        }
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
            "a+?+",
            "a{",
            "a{x}",
            "/{id}",
            "a{,3}",
            "a{ 2}",
            "a{2 }",
            "a{2,1}",
            "a{2",
            "a{2,",
            "a{99999999999}",
            "(?x)a{ 2}",
            "(?x)a{2# c}",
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
            "^a{2}b{2,}?c{2,2}+d*?(e|f){0}$",
            "[{]\\{\\Q{2}\\E}",
            "(?x)a {2} # {",
            "(?x)a{2 }",
            "(?x)a{2, 3}",
            "(?x)a{2# c\n}",
            "(?x)a{2 , }",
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

    /// Java repeats what is already repeated, or nothing; the engine would read the braces as text.
    #[test]
    fn a_count_with_no_single_thing_before_it_is_refused() {
        for refused in [
            "a{2}{3}",
            "a+{2}",
            "a*?{2}",
            "a{2}+{2}",
            "(?x)a{2} {2}",
            "(?x)a* #c\n? {2}",
            "{2}",
            "a|{2}",
            "({2})a",
            "(?:{2})a",
            "(?i:{2})a",
            "(?<id>{2})a",
            "(?<={2})a",
            "(?x) {2}",
            "(?x)( {2})",
        ] {
            assert!(compile(refused).is_err(), "{refused}");
        }
        let regex = compile("^(?x)a* #c\n? (?<id> b{2} )$").unwrap();
        assert!(regex.is_match("aabb").unwrap() && !regex.is_match("ab").unwrap());
        let regex = compile("^(?x)a{1 #c\n 0 , 1 1 }$").unwrap();
        assert!(regex.is_match(&"a".repeat(11)).unwrap() && !regex.is_match("a").unwrap());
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
