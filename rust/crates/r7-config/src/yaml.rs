//! YAML text to a tree, as the Java loader reads it before binding: Jackson's YAML parser over
//! snakeyaml-engine, with YAML 1.2's JSON schema for untagged plain scalars.
//!
//! `compat/vectors/yaml-trees.json` is the contract: for each text, the tree with every node's
//! type, where each value and key was written, or the position at which the text is refused.

use std::collections::HashMap;

use saphyr_parser::{Event, Parser, ScalarStyle, Span, Tag};

use crate::problem::{ConfigProblem, Position};

/// A node as Jackson's tree model holds it. The number variants follow Jackson's choice of node:
/// an integer that fits an `int` is `Int`, one that fits a `long` is `Long`, any other `BigInt`.
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Null,
    Bool(bool),
    Int(i32),
    Long(i64),
    /// The decimal digits, with a leading `-` when negative.
    BigInt(String),
    /// Text, and a float of the JSON schema as it was written (`1.10`, `1e3`, `.inf`): Java keeps
    /// a float as text, since no setting is a float that text would not serve.
    Str(String),
    /// In the order the keys were first written. A key written twice keeps its first place and
    /// takes its last value.
    Map(Vec<(String, Node)>),
    Seq(Vec<Node>),
}

impl Node {
    /// The value at `key` of a map.
    pub fn get(&self, key: &str) -> Option<&Node> {
        match self {
            Node::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
}

/// A parsed config file.
#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    /// `None` for a file with no content (empty, or only comments).
    pub root: Option<Node>,
    /// Where each value was written, by JSON Pointer; for a node written more than once (a
    /// duplicate key), the first place.
    pub positions: HashMap<String, Position>,
    /// Where the key holding each member of a mapping was written, by the member's JSON Pointer.
    pub key_positions: HashMap<String, Position>,
}

impl Document {
    /// Where the node at `pointer` was written as an operator looks for it: its key, for a member
    /// of a mapping; the node itself, for an entry of a list or the root.
    pub fn key_position_of(&self, pointer: &str) -> Option<Position> {
        self.key_positions
            .get(pointer)
            .or_else(|| self.positions.get(pointer))
            .copied()
    }
}

/// Java's `ConfigurationManager.decode`: a config file's bytes as strict UTF-8, a malformed file
/// refused as a problem in it (`<file>: is not valid UTF-8`) rather than read with replacement
/// characters.
pub fn decode(file: &std::path::Path, bytes: Vec<u8>) -> Result<String, crate::ConfigError> {
    String::from_utf8(bytes).map_err(|_| {
        crate::ConfigError::new(vec![ConfigProblem::new(None, "is not valid UTF-8")]).in_file(file, |_| None)
    })
}

/// Reads `text` as one YAML document, or the problem that stops it, at its position.
pub fn parse(text: &str) -> Result<Document, ConfigProblem> {
    let chars: Vec<char> = text.chars().collect();
    // The YAML parser's own limit in Java, refused there before parsing
    if chars.len() > MAX_CHARACTERS {
        return Err(ConfigProblem::new(
            None,
            format!(
                "a config file holds at most {MAX_CHARACTERS} characters; this one has {}",
                chars.len()
            ),
        ));
    }
    let mut builder = Builder::default();
    // A second document, an alias or a key that is not text: Java finds these in a pass of its
    // own and tags in another, and reports whichever comes first, the tag where both are at
    // one place. So after one of these only tags are looked for, up to where it was found.
    let mut pending: Option<ConfigProblem> = None;
    for event in Parser::new_from_str(text) {
        if let (Some(found), Err(_)) = (&pending, &event) {
            return Err(found.clone());
        }
        let (event, span) = event.map_err(|e| {
            let mark = e.marker();
            let position = Position {
                line: mark.line() as u32,
                column: mark.col() as u32 + 1,
            };
            if e.info().contains("unknown anchor") {
                builder
                    .value_pointer(position)
                    .err()
                    .unwrap_or_else(|| alias_problem(&chars, mark.index(), position))
            } else if let Some(tag) = e
                .info()
                .contains("invalid UTF-8 codepoint")
                .then(|| escaped_tag_problem(&chars, mark.index(), position))
                .flatten()
            {
                tag
            } else if e.info() == "recursion limit exceeded" {
                // saphyr counts flow levels to 255 and scans ahead of its events, so it stops
                // before the level Java refuses is read: read the text up to here again, which
                // holds that level
                let prefix: String = chars[..mark.index().min(chars.len())].iter().collect();
                parse(&prefix)
                    .err()
                    .unwrap_or_else(|| problem(position, format!("invalid YAML: {}", e.info())))
            } else {
                problem(position, format!("invalid YAML: {}", e.info()))
            }
        })?;
        if let Some(found) = &pending {
            let position = position_of(&span);
            let found_at = found.position.unwrap_or(position);
            if let Some(tag) = event_tag_problem(&event, position, &chars, span.start.index())
                && position <= found_at
            {
                return Err(tag);
            }
            if position > found_at {
                return Err(found.clone());
            }
            continue;
        }
        match builder.event(event, span, &chars) {
            Ok(()) => {}
            Err(Stop::Now(problem)) => return Err(problem),
            Err(Stop::Shape(problem)) => pending = Some(problem),
        }
    }
    if let Some(found) = pending.or(builder.number_problem) {
        return Err(found);
    }
    Ok(Document {
        root: builder.root,
        positions: builder.positions,
        key_positions: builder.key_positions,
    })
}

/// Why reading stopped at an event.
enum Stop {
    /// A problem nothing after it can come before.
    Now(ConfigProblem),
    /// A second document, an alias or a key that is not text, which a tag at the same place
    /// comes before.
    Shape(ConfigProblem),
}

/// The refusal of the tag on `event`, if it has one Java does not read.
fn event_tag_problem(event: &Event, position: Position, chars: &[char], index: usize) -> Option<ConfigProblem> {
    match event {
        Event::Scalar(_, _, _, tag) => tag_problem(tag.as_deref(), true, position, chars, index),
        Event::MappingStart(_, tag) | Event::SequenceStart(_, tag) => {
            tag_problem(tag.as_deref(), false, position, chars, index)
        }
        _ => None,
    }
}

fn problem(position: Position, message: impl Into<String>) -> ConfigProblem {
    let mut problem = ConfigProblem::new(None, message);
    problem.position = Some(position);
    problem
}

/// The Java loader's refusal of an alias, which Jackson would read as the anchor's name. `index`
/// is the parser's own character index of the `*`, which a line and column cannot give back
/// after a byte order mark or a bare CR line break.
fn alias_problem(chars: &[char], index: usize, position: Position) -> ConfigProblem {
    let name: String = chars
        .get(index..)
        .unwrap_or_default()
        .iter()
        .skip_while(|c| **c != '*')
        .skip(1)
        // YAML's ns-anchor-char: any printable character but a blank, a line break, a byte order
        // mark or a flow indicator, so a no-break space is part of the name
        .take_while(|c| !matches!(c, ' ' | '\t' | '\r' | '\n' | '\u{FEFF}' | ',' | '[' | ']' | '{' | '}'))
        .collect();
    problem(
        position,
        format!("*{name} is an alias, which r7 does not read; write the value out in full"),
    )
}

/// Where snakeyaml-engine places an empty value: just after the indicator before it (`a:`,
/// `- `). saphyr-parser places it on the indicator, or after the blanks that follow it.
fn empty_value_position(chars: &[char], span: &Span) -> Option<Position> {
    let mut index = span.start.index().min(chars.len());
    let mut column = span.start.col();
    loop {
        match chars.get(index) {
            Some(':' | '-') => {
                return Some(Position {
                    line: span.start.line() as u32,
                    column: column as u32 + 2,
                });
            }
            _ if index == 0 || column == 0 => return None,
            _ if matches!(chars[index - 1], ' ' | '\t' | ':' | '-') => {
                index -= 1;
                column -= 1;
            }
            _ => return None,
        }
    }
}

/// The first `%YAML` directive in `chars[from..to]` naming a major version other than 1, at the
/// directive, as Java refuses it. saphyr has checked the directives' syntax already. `to` can be too
/// far, also past the end: saphyr counts a directive's name and parameters in bytes.
fn version_problem(chars: &[char], from: usize, to: usize) -> Option<ConfigProblem> {
    let chars = &chars[..to.min(chars.len())];
    let mut line_start = true;
    for index in from..chars.len() {
        let c = chars[index];
        if line_start && chars[index..].starts_with(&['-'; 3]) {
            return None;
        }
        if line_start && c == '%' {
            let rest: String = chars[index + 1..]
                .iter()
                .take_while(|c| !matches!(c, '\n' | '\r'))
                .collect();
            if let Some(version) = rest.strip_prefix("YAML")
                && version.starts_with([' ', '\t'])
            {
                let version = version.trim_start_matches([' ', '\t']);
                let (major, minor) = version.split_once('.')?;
                let minor: String = minor.chars().take_while(char::is_ascii_digit).collect();
                let (major, minor) = (major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?);
                if major != 1 {
                    return Some(problem(
                        line_and_column(chars, index),
                        format!(
                            "invalid YAML: %YAML {major}.{minor} is a version r7 does not read; write a 1.x version or leave the directive out"
                        ),
                    ));
                }
            }
        }
        // A byte order mark leaves the first line where it starts
        if c != '\u{FEFF}' {
            line_start = c == '\n' || (c == '\r' && chars.get(index + 1) != Some(&'\n'));
        }
    }
    None
}

/// The line and column of `chars[index]`, counting a line break as YAML does.
fn line_and_column(chars: &[char], index: usize) -> Position {
    let mut line = 1;
    let mut column = 1;
    let mut i = 0;
    while i < index {
        match chars[i] {
            '\r' if chars.get(i + 1) == Some(&'\n') => {
                i += 1;
                line += 1;
                column = 1;
            }
            '\n' | '\r' => {
                line += 1;
                column = 1;
            }
            _ => column += 1,
        }
        i += 1;
    }
    Position { line, column }
}

fn position_of(span: &Span) -> Position {
    Position {
        line: span.start.line() as u32,
        column: span.start.col() as u32 + 1,
    }
}

enum Frame {
    Map {
        pointer: String,
        entries: Vec<(String, Node)>,
        /// Where each key is in `entries`, so a repeated key replaces its value in place.
        index: HashMap<String, usize>,
        key: Option<String>,
    },
    Seq {
        pointer: String,
        items: Vec<Node>,
    },
}

#[derive(Default)]
struct Builder {
    stack: Vec<Frame>,
    root: Option<Node>,
    documents: usize,
    positions: HashMap<String, Position>,
    key_positions: HashMap<String, Position>,
    /// The first number too long to read, refused only if nothing else is wrong.
    number_problem: Option<ConfigProblem>,
    /// Where the next document's directives may start: after the previous document's end.
    prologue_from: usize,
}

impl Builder {
    fn event(&mut self, event: Event, span: Span, chars: &[char]) -> Result<(), Stop> {
        let position = position_of(&span);
        match event {
            Event::Scalar(value, style, anchor, tag) => {
                if let Some(Frame::Map {
                    pointer,
                    key: key @ None,
                    ..
                }) = self.stack.last_mut()
                {
                    if let Some(problem) = tag_problem(tag.as_deref(), true, position, chars, span.start.index()) {
                        return Err(Stop::Now(problem));
                    }
                    let child = format!("{pointer}/{}", escape(&value));
                    self.key_positions.entry(child).or_insert(position);
                    *key = Some(value.into_owned());
                    return Ok(());
                }
                // An anchor already starts the value where Java places it
                let at = if value.is_empty() && style == ScalarStyle::Plain && tag.is_none() && anchor == 0 {
                    empty_value_position(chars, &span).unwrap_or(position)
                } else {
                    position
                };
                if let Some(problem) = tag_problem(tag.as_deref(), true, position, chars, span.start.index()) {
                    return Err(Stop::Now(problem));
                }
                let pointer = self.value_pointer(at).map_err(Stop::Shape)?;
                self.positions.entry(pointer).or_insert(at);
                let node = scalar(&value, style, tag.as_deref());
                // Java counts the sign too, and refuses the number only when nothing else is
                // wrong: its limits are checked as values are read, after the passes that find
                // syntax errors, tags, aliases and second documents
                if matches!(node, Node::Int(_) | Node::Long(_) | Node::BigInt(_))
                    && value.chars().count() > MAX_NUMBER_LENGTH
                    && self.number_problem.is_none()
                {
                    self.number_problem = Some(problem(
                        position,
                        format!("invalid YAML: a number longer than {MAX_NUMBER_LENGTH} characters"),
                    ));
                }
                self.add(node);
            }
            Event::MappingStart(_, ref tag) | Event::SequenceStart(_, ref tag) => {
                if let Some(problem) = tag_problem(tag.as_deref(), false, position, chars, span.start.index()) {
                    return Err(Stop::Now(problem));
                }
                if let Some(Frame::Map { key: None, .. }) = self.stack.last() {
                    return Err(Stop::Shape(problem(
                        position,
                        "invalid YAML: a key must be text, not a mapping or a list",
                    )));
                }
                // Java counts the root as the first level and finds this in its token pass
                if self.stack.len() >= MAX_NESTING {
                    return Err(Stop::Shape(problem(
                        position,
                        format!("invalid YAML: nested more than {MAX_NESTING} levels deep"),
                    )));
                }
                let pointer = self.value_pointer(position).map_err(Stop::Shape)?;
                self.positions.entry(pointer.clone()).or_insert(position);
                self.stack.push(match event {
                    Event::MappingStart(..) => Frame::Map {
                        pointer,
                        entries: Vec::new(),
                        index: HashMap::new(),
                        key: None,
                    },
                    _ => Frame::Seq {
                        pointer,
                        items: Vec::new(),
                    },
                });
            }
            Event::MappingEnd | Event::SequenceEnd => {
                let node = match self.stack.pop() {
                    Some(Frame::Map { entries, .. }) => Node::Map(entries),
                    Some(Frame::Seq { items, .. }) => Node::Seq(items),
                    None => return Ok(()),
                };
                self.add(node);
            }
            Event::Alias(_) => {
                self.value_pointer(position).map_err(Stop::Shape)?;
                return Err(Stop::Shape(alias_problem(chars, span.start.index(), position)));
            }
            Event::DocumentStart(explicit) => {
                self.documents += 1;
                // Directives stand only before an explicit start: saphyr reads every version
                if explicit && let Some(problem) = version_problem(chars, self.prologue_from, span.start.index()) {
                    return Err(Stop::Now(problem));
                }
            }
            Event::DocumentEnd => self.prologue_from = span.end.index(),
            _ => {}
        }
        Ok(())
    }

    /// The pointer of the value about to be added, or the refusal of a second document.
    fn value_pointer(&self, position: Position) -> Result<String, ConfigProblem> {
        match self.stack.last() {
            Some(Frame::Map { pointer, key, .. }) => Ok(format!("{pointer}/{}", escape(key.as_deref().unwrap_or("")))),
            Some(Frame::Seq { pointer, items }) => Ok(format!("{pointer}/{}", items.len())),
            None if self.root.is_some() || self.documents > 1 => Err(problem(
                position,
                "a second YAML document starts here; a config file holds one",
            )),
            None => Ok(String::new()),
        }
    }

    fn add(&mut self, node: Node) {
        match self.stack.last_mut() {
            Some(Frame::Map {
                entries, index, key, ..
            }) => {
                let key = key.take().unwrap_or_default();
                match index.get(&key) {
                    Some(&at) => entries[at].1 = node,
                    None => {
                        index.insert(key.clone(), entries.len());
                        entries.push((key, node));
                    }
                }
            }
            Some(Frame::Seq { items, .. }) => items.push(node),
            None => self.root = Some(node),
        }
    }
}

/// A JSON Pointer reference token: `~` as `~0`, `/` as `~1`.
fn escape(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

/// A scalar as Jackson's YAML parser types it. The caller has refused every tag but `!!str`
/// and the non-specific `!`, both of which make the value text.
fn scalar(value: &str, style: ScalarStyle, tag: Option<&Tag>) -> Node {
    if tag.is_none() && style == ScalarStyle::Plain {
        implicit(value)
    } else {
        Node::Str(value.to_owned())
    }
}

/// The refusal of a tag the Java loader does not read, or `None` for `!!str` on a scalar and the
/// non-specific `!`. `index` is the parser's character index of the node, where its anchor or
/// tag is written.
fn tag_problem(
    tag: Option<&Tag>,
    scalar: bool,
    position: Position,
    chars: &[char],
    index: usize,
) -> Option<ConfigProblem> {
    let tag = tag?;
    // The parser decodes a %-escape in a tag as a character of its own rather than as a byte of
    // UTF-8, so `!a%C3%A9` would read as `!a쎩` where Java names `!aé`
    let full = match written_tag(chars, index) {
        Some(WrittenTag::Verbatim(text)) if text.contains('%') => percent_decoded(&text),
        Some(WrittenTag::Shorthand(suffix)) if suffix.contains('%') => {
            format!("{}{}", tag.handle, percent_decoded(&suffix))
        }
        _ => format!("{}{}", tag.handle, tag.suffix),
    };
    if full == "!" || (scalar && full == "tag:yaml.org,2002:str") {
        return None;
    }
    let shorthand = full
        .strip_prefix("tag:yaml.org,2002:")
        .map_or_else(|| full.clone(), |name| format!("!!{name}"));
    Some(problem(
        position,
        format!("{shorthand} is a YAML tag, which r7 does not read; write the value without it"),
    ))
}

/// The refusal of a tag whose %-escapes the parser could not decode (it reads three- and
/// four-byte UTF-8 escapes as characters of their own), where Java decodes them: the tag the
/// error at `index` is in, at its start.
fn escaped_tag_problem(chars: &[char], index: usize, position: Position) -> Option<ConfigProblem> {
    let index = index.min(chars.len());
    let before = &chars[..index];
    // A verbatim tag may hold flow indicators; a shorthand one starts after a blank or one of them
    let verbatim = before
        .windows(2)
        .rposition(|w| w == ['!', '<'])
        .filter(|at| !before[*at..].contains(&'>'));
    let start = verbatim.unwrap_or_else(|| {
        before
            .iter()
            .rposition(|c| is_yaml_blank(*c) || matches!(c, '[' | '{' | ','))
            .map_or(0, |b| b + 1)
    });
    let shorthand = match written_tag(chars, start)? {
        WrittenTag::Verbatim(text) => {
            let full = percent_decoded(&text);
            full.strip_prefix("tag:yaml.org,2002:")
                .map_or_else(|| full.clone(), |name| format!("!!{name}"))
        }
        WrittenTag::Shorthand(suffix) => {
            let written: String = chars[start..]
                .iter()
                .take_while(|c| **c == '!' || !is_tag_end(**c))
                .collect();
            let handle_end = written.rfind('!')? + 1;
            // A handle a %TAG directive declares is shown as written, not resolved
            format!("{}{}", &written[..handle_end], percent_decoded(&suffix))
        }
    };
    if shorthand.contains('\u{FFFD}') {
        return None;
    }
    // Java places a node, and so its tag, where its anchor is written
    let blanks = chars[..start]
        .iter()
        .rev()
        .take_while(|c| matches!(c, ' ' | '\t'))
        .count();
    let anchor = chars[..start - blanks]
        .iter()
        .rposition(|c| is_tag_end(*c))
        .map_or(0, |b| b + 1);
    let node = if blanks > 0 && chars.get(anchor) == Some(&'&') {
        anchor
    } else {
        start
    };
    let column = position.column.checked_sub(u32::try_from(index - node).ok()?)?;
    Some(problem(
        Position {
            line: position.line,
            column,
        },
        format!("{shorthand} is a YAML tag, which r7 does not read; write the value without it"),
    ))
}

enum WrittenTag {
    /// `!<tag:example.com,2026:x>`: the text between the brackets.
    Verbatim(String),
    /// `!x`, `!!x` or `!e!x`: the text after the handle.
    Shorthand(String),
}

/// The tag as written at `index`, past the node's anchor if it has one.
fn written_tag(chars: &[char], index: usize) -> Option<WrittenTag> {
    let mut rest = chars.get(index..)?;
    if rest.first() == Some(&'&') {
        let name = rest.iter().position(|c| is_yaml_blank(*c)).unwrap_or(rest.len());
        rest = &rest[name..];
        let blanks = rest.iter().position(|c| !is_yaml_blank(*c)).unwrap_or(rest.len());
        rest = &rest[blanks..];
    }
    if rest.first() != Some(&'!') {
        return None;
    }
    if rest.get(1) == Some(&'<') {
        let end = rest.iter().position(|c| *c == '>')?;
        return Some(WrittenTag::Verbatim(rest[2..end].iter().collect()));
    }
    let end = rest.iter().position(|c| is_tag_end(*c)).unwrap_or(rest.len());
    let token = &rest[..end];
    let handle = token.iter().rposition(|c| *c == '!')?;
    Some(WrittenTag::Shorthand(token[handle + 1..].iter().collect()))
}

/// Where a shorthand tag ends: a blank, or a flow indicator, which a tag character cannot be.
fn is_tag_end(c: char) -> bool {
    is_yaml_blank(c) || matches!(c, ',' | '[' | ']' | '{' | '}')
}

fn is_yaml_blank(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n' | '\u{FEFF}')
}

/// `text` with its %-escapes decoded as bytes of UTF-8, as snakeyaml-engine decodes a tag.
fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = if bytes[i] == b'%' {
            text.get(i + 1..i + 3).and_then(|hex| u8::from_str_radix(hex, 16).ok())
        } else {
            None
        };
        match escaped {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// YAML 1.2's JSON schema, as snakeyaml-engine's `JsonScalarResolver` applies it to an untagged
/// plain scalar.
fn implicit(value: &str) -> Node {
    match value {
        "" | "null" => Node::Null,
        "true" => Node::Bool(true),
        "false" => Node::Bool(false),
        _ if is_json_int(value) => integer(value),
        _ if is_json_float(value) => Node::Str(value.to_owned()),
        _ => Node::Str(value.to_owned()),
    }
}

/// `-?(0|[1-9][0-9]*)`
fn is_json_int(value: &str) -> bool {
    let digits = value.strip_prefix('-').unwrap_or(value);
    match digits.as_bytes() {
        [b'0'] => true,
        [b'1'..=b'9', rest @ ..] => rest.iter().all(u8::is_ascii_digit),
        _ => false,
    }
}

/// `-?(0|[1-9][0-9]*)(\.[0-9]*)?([eE][-+]?[0-9]+)?`, `-?\.inf` or `\.nan`
fn is_json_float(value: &str) -> bool {
    if matches!(value, ".inf" | "-.inf" | ".nan") {
        return true;
    }
    let bytes = value.strip_prefix('-').unwrap_or(value).as_bytes();
    let mut i = match bytes {
        [b'0', ..] => 1,
        [b'1'..=b'9', ..] => 1 + bytes[1..].iter().take_while(|b| b.is_ascii_digit()).count(),
        _ => return false,
    };
    if bytes.get(i) == Some(&b'.') {
        i += 1 + bytes[i + 1..].iter().take_while(|b| b.is_ascii_digit()).count();
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'-' | b'+')) {
            i += 1;
        }
        let digits = bytes[i..].iter().take_while(|b| b.is_ascii_digit()).count();
        if digits == 0 {
            return false;
        }
        i += digits;
    }
    i == bytes.len()
}

/// A decimal integer in Jackson's node for its size.
/// Jackson's `StreamReadConstraints` default: a longer number is refused as it is read.
const MAX_NUMBER_LENGTH: usize = 1000;

/// How many characters a config file may hold, as Java allows: its YAML parser's limit.
const MAX_CHARACTERS: usize = 3 * 1024 * 1024;

/// How deep mappings and lists may nest, the root counted, as Java allows.
const MAX_NESTING: usize = 100;

fn integer(digits: &str) -> Node {
    if let Ok(v) = digits.parse::<i32>() {
        Node::Int(v)
    } else if let Ok(v) = digits.parse::<i64>() {
        Node::Long(v)
    } else {
        let negative = digits.starts_with('-');
        let magnitude = digits.trim_start_matches(['-', '+']).trim_start_matches('0');
        Node::BigInt(format!("{}{}", if negative { "-" } else { "" }, magnitude))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_schema_numbers() {
        assert!(is_json_int("0") && is_json_int("-0") && is_json_int("10"));
        assert!(!is_json_int("007") && !is_json_int("+1") && !is_json_int("1_000"));
        assert!(is_json_float("1.") && is_json_float("1e3") && is_json_float("-1.5E-3") && is_json_float("-.inf"));
        assert!(!is_json_float(".5") && !is_json_float("1.5e") && !is_json_float("01.5") && !is_json_float(".Inf"));
    }

    /// saphyr counts what a directive says in bytes, which are more than its characters here
    #[test]
    fn a_directive_that_is_not_ascii_moves_no_end() {
        for text in ["%ééééééééé\n---\na", "%a ééééééééé\n---\na"] {
            assert_eq!(parse(text).unwrap().root, Some(Node::Str("a".to_owned())), "{text}");
        }
        let in_the_document = "%éééééééééééééééééééé\n---\n'a\n\n%YAML 2.0\n'\n";
        assert!(parse(in_the_document).is_ok());
        let after = "%éééé\n%YAML 2.0\n---\na";
        assert!(parse(after).unwrap_err().message.contains("%YAML 2.0"));
    }

    #[test]
    fn a_second_document_is_refused_before_what_it_holds() {
        for yaml in ["a: 1\n---\n*missing\n", "a: &x 1\n---\n*x\n"] {
            let problem = parse(yaml).unwrap_err();
            assert_eq!(problem.position, Some(Position { line: 3, column: 1 }), "{yaml:?}");
            assert_eq!(
                problem.message,
                "a second YAML document starts here; a config file holds one"
            );
        }
        // Java reads tags in a pass of their own, and a tag at the same place wins
        let problem = parse("a: 1\n---\n!!int 5\n").unwrap_err();
        assert_eq!(problem.position, Some(Position { line: 3, column: 1 }));
        assert!(
            problem.message.starts_with("!!int is a YAML tag"),
            "{}",
            problem.message
        );
    }

    #[test]
    fn an_alias_is_named_after_a_byte_order_mark_or_a_bare_cr() {
        for yaml in ["\u{FEFF}a: *missing", "a: 1\rb: *missing", "a: &x 1\rb: *x"] {
            let problem = parse(yaml).unwrap_err();
            assert!(problem.message.starts_with("*"), "{yaml:?}: {}", problem.message);
            assert!(!problem.message.starts_with("**"), "{yaml:?}: {}", problem.message);
            assert!(
                problem.message.starts_with("*missing ") || problem.message.starts_with("*x "),
                "{yaml:?}: {}",
                problem.message
            );
        }
    }

    #[test]
    fn a_file_over_the_limit_is_refused_as_java_refuses_it() {
        // YamlSizeLimitTest asserts the same line in Java
        let yaml = format!("a: {}", "x".repeat(MAX_CHARACTERS - 2));
        let problem = parse(&yaml).unwrap_err();
        assert_eq!(problem.position, None);
        assert_eq!(
            problem.message,
            "a config file holds at most 3145728 characters; this one has 3145729"
        );
        // Characters, not bytes: under the limit however many bytes each takes
        let yaml = format!("a: {}", "\u{1F600}".repeat(MAX_CHARACTERS / 2));
        assert!(parse(&yaml).is_ok());
    }

    #[test]
    fn duplicate_keys_keep_the_first_place_and_the_last_value() {
        let doc = parse("a: 1\nb: 2\na: 3\n").unwrap();
        assert_eq!(
            doc.root,
            Some(Node::Map(vec![("a".into(), Node::Int(3)), ("b".into(), Node::Int(2))]))
        );
        assert_eq!(doc.positions["/a"], Position { line: 1, column: 4 });
        // Not in alphabetical order, which a JSON object comparison would not notice
        let doc = parse("b: 1\na: 2\nb: 3\n").unwrap();
        assert_eq!(
            doc.root,
            Some(Node::Map(vec![("b".into(), Node::Int(3)), ("a".into(), Node::Int(2))]))
        );
    }
}
