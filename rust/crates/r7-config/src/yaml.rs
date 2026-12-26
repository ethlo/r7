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
    Double(f64),
    Str(String),
    Binary(Vec<u8>),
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

/// Reads `text` as one YAML document, or the problem that stops it, at its position.
pub fn parse(text: &str) -> Result<Document, ConfigProblem> {
    let chars: Vec<char> = text.chars().collect();
    let mut builder = Builder::default();
    for event in Parser::new_from_str(text) {
        let (event, span) = event.map_err(|e| {
            let mark = e.marker();
            let position = Position {
                line: mark.line() as u32,
                column: mark.col() as u32 + 1,
            };
            if e.info().contains("unknown anchor") {
                alias_problem(&chars, position)
            } else {
                problem(position, format!("invalid YAML: {}", e.info()))
            }
        })?;
        builder.event(event, span, &chars)?;
    }
    Ok(Document {
        root: builder.root,
        positions: builder.positions,
        key_positions: builder.key_positions,
    })
}

fn problem(position: Position, message: impl Into<String>) -> ConfigProblem {
    let mut problem = ConfigProblem::new(None, message);
    problem.position = Some(position);
    problem
}

/// The Java loader's refusal of an alias, which Jackson would read as the anchor's name.
fn alias_problem(chars: &[char], position: Position) -> ConfigProblem {
    let start = index_of(chars, position);
    let name: String = chars[start..]
        .iter()
        .skip(1)
        .take_while(|c| !c.is_whitespace() && !matches!(c, ',' | '[' | ']' | '{' | '}'))
        .collect();
    problem(
        position,
        format!("*{name} is an alias, which r7 does not read; write the value out in full"),
    )
}

/// The index in `chars` of a 1-based line and column.
fn index_of(chars: &[char], position: Position) -> usize {
    let mut line = 1u32;
    let mut start = 0;
    for (i, c) in chars.iter().enumerate() {
        if line == position.line {
            break;
        }
        if *c == '\n' {
            line += 1;
            start = i + 1;
        }
    }
    (start + position.column as usize - 1).min(chars.len())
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
}

impl Builder {
    fn event(&mut self, event: Event, span: Span, chars: &[char]) -> Result<(), ConfigProblem> {
        let position = position_of(&span);
        match event {
            Event::Scalar(value, style, _, tag) => {
                if let Some(Frame::Map {
                    pointer,
                    key: key @ None,
                    ..
                }) = self.stack.last_mut()
                {
                    let child = format!("{pointer}/{}", escape(&value));
                    self.key_positions.entry(child).or_insert(position);
                    *key = Some(value.into_owned());
                    return Ok(());
                }
                let position = if value.is_empty() && style == ScalarStyle::Plain && tag.is_none() {
                    empty_value_position(chars, &span).unwrap_or(position)
                } else {
                    position
                };
                let pointer = self.value_pointer(position)?;
                self.positions.entry(pointer).or_insert(position);
                let node = scalar(&value, style, tag.as_deref());
                self.add(node);
            }
            Event::MappingStart(..) | Event::SequenceStart(..) => {
                if let Some(Frame::Map { key: None, .. }) = self.stack.last() {
                    return Err(problem(
                        position,
                        "invalid YAML: a key must be text, not a mapping or a list",
                    ));
                }
                let pointer = self.value_pointer(position)?;
                self.positions.entry(pointer.clone()).or_insert(position);
                self.stack.push(match event {
                    Event::MappingStart(..) => Frame::Map {
                        pointer,
                        entries: Vec::new(),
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
            Event::Alias(_) => return Err(alias_problem(chars, position)),
            Event::DocumentStart(_) => self.documents += 1,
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
            Some(Frame::Map { entries, key, .. }) => {
                let key = key.take().unwrap_or_default();
                match entries.iter_mut().find(|(k, _)| *k == key) {
                    Some(entry) => entry.1 = node,
                    None => entries.push((key, node)),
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

/// A scalar as Jackson's YAML parser types it.
fn scalar(value: &str, style: ScalarStyle, tag: Option<&Tag>) -> Node {
    let Some(tag) = tag else {
        return if style == ScalarStyle::Plain {
            implicit(value)
        } else {
            Node::Str(value.to_owned())
        };
    };
    let full = format!("{}{}", tag.handle, tag.suffix);
    let name = full
        .strip_prefix("tag:yaml.org,2002:")
        .map(|rest| rest.split(',').next().unwrap_or(""))
        .unwrap_or(&full);
    match name {
        "binary" => Node::Binary(base64_mime(value.trim())),
        "bool" => match_bool(value).map_or_else(|| Node::Str(value.to_owned()), Node::Bool),
        _ if value.is_empty() => Node::Str(String::new()),
        "int" => tagged_int(value),
        "float" => float(value),
        "null" => Node::Null,
        _ => Node::Str(value.to_owned()),
    }
}

/// YAML 1.2's JSON schema, as snakeyaml-engine's `JsonScalarResolver` applies it to an untagged
/// plain scalar.
fn implicit(value: &str) -> Node {
    match value {
        "" | "null" => Node::Null,
        "true" => Node::Bool(true),
        "false" => Node::Bool(false),
        _ if is_json_int(value) => integer(value),
        _ if is_json_float(value) => float(value),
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

/// Jackson's `true`/`false` in any case, for a `!!bool` scalar.
fn match_bool(value: &str) -> Option<bool> {
    if value.eq_ignore_ascii_case("true") {
        Some(true)
    } else if value.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

/// A decimal integer in Jackson's node for its size.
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

/// A `!!int` scalar as Jackson decodes it: a sign, then `0b`, `0o`, `0x` or decimal digits, with
/// underscores ignored and leading zeros read as decimal. Anything else stays text.
fn tagged_int(value: &str) -> Node {
    let (negative, rest) = match value.as_bytes()[0] {
        b'-' => (true, &value[1..]),
        b'+' => (false, &value[1..]),
        _ => (false, value),
    };
    let (radix, digits) = match rest.as_bytes() {
        [b'0', b'b' | b'B', ..] => (2, &rest[2..]),
        [b'0', b'o', ..] => (8, &rest[2..]),
        [b'0', b'x' | b'X', ..] => (16, &rest[2..]),
        _ => (10, rest),
    };
    let cleaned: String = digits.chars().filter(|c| *c != '_').collect();
    if cleaned.is_empty() || !cleaned.chars().all(|c| c.is_digit(radix)) {
        return Node::Str(value.to_owned());
    }
    match i128::from_str_radix(&cleaned, radix) {
        Ok(v) => integer(&(if negative { -v } else { v }).to_string()),
        Err(_) if radix == 10 => integer(&format!("{}{cleaned}", if negative { "-" } else { "" })),
        Err(_) => Node::Str(value.to_owned()),
    }
}

/// A float as Jackson reads it: `.inf` and `.nan` in their YAML spellings, otherwise Java's
/// `Double.parseDouble` of the text with underscores removed.
fn float(value: &str) -> Node {
    let (sign, rest) = match value.as_bytes().first() {
        Some(b'-') => (-1.0, &value[1..]),
        Some(b'+') => (1.0, &value[1..]),
        _ => (1.0, value),
    };
    if matches!(rest, ".inf" | ".Inf" | ".INF") {
        return Node::Double(sign * f64::INFINITY);
    }
    if matches!(value, ".nan" | ".NaN" | ".NAN") {
        return Node::Double(f64::NAN);
    }
    let cleaned: String = value.chars().filter(|c| *c != '_').collect();
    let cleaned = cleaned.strip_prefix('+').unwrap_or(&cleaned);
    // Rust reads "1." and "1e400" as Java does (1.0, infinity), but not a trailing type suffix,
    // which a YAML float never has.
    cleaned
        .parse::<f64>()
        .map_or_else(|_| Node::Str(value.to_owned()), Node::Double)
}

/// Base64 as Java's MIME decoder reads it: characters outside the alphabet are skipped.
fn base64_mime(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0;
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => continue,
        };
        buffer = (buffer << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    out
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

    #[test]
    fn mime_base64() {
        assert_eq!(base64_mime("aGk="), b"hi");
        assert_eq!(base64_mime("aG\nk="), b"hi");
    }

    #[test]
    fn duplicate_keys_keep_the_first_place_and_the_last_value() {
        let doc = parse("a: 1\nb: 2\na: 3\n").unwrap();
        assert_eq!(
            doc.root,
            Some(Node::Map(vec![("a".into(), Node::Int(3)), ("b".into(), Node::Int(2))]))
        );
        assert_eq!(doc.positions["/a"], Position { line: 1, column: 4 });
    }
}
