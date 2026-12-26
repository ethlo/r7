//! Binding a YAML tree to r7's settings, as the Java loader's Jackson mapper binds it: the same
//! values accepted, the same refused, and the same message at the same path for each refusal.
//!
//! `compat/vectors/yaml-binding.json` is the contract: every kind of setting r7 has, bound from
//! the same set of YAML values.
//!
//! Settings are plain `serde` types. A setting Java leaves `null` when it is not written is an
//! `Option`; a primitive one takes `#[serde(default)]`. A record refuses keys it does not have
//! (as `FAIL_ON_UNKNOWN_PROPERTIES` does), whatever its `serde` attributes say.

use std::fmt;
use std::time::Duration;

use serde::de::{self, DeserializeOwned, DeserializeSeed, IntoDeserializer, Visitor};

use crate::human_units;
use crate::problem::{ConfigError, ConfigProblem};
use crate::source::{Step, path_of};
use crate::validation::{is_blank, java_strip};
use crate::yaml::Node;

/// Binds `node`, the root of a file's tree, to `T`; a refusal names the path where it happened
/// as an operator reads it.
pub fn bind<T: DeserializeOwned>(node: &Node) -> Result<T, ConfigError> {
    T::deserialize(NodeDeserializer {
        node,
        root: node,
        steps: Vec::new(),
    })
    .map_err(|e| ConfigError::new(vec![e.0]))
}

/// Binds `node`, a value read on its own (a filter's or a predicate's settings), to `T`; a
/// refusal names the path within it after `prefix`, as Java's `ConfigMessages.problemOf` joins
/// them.
pub fn bind_value<T: DeserializeOwned>(node: &Node, prefix: Option<&str>) -> Result<T, ConfigProblem> {
    T::deserialize(NodeDeserializer {
        node,
        root: node,
        steps: Vec::new(),
    })
    .map_err(|e| {
        let mut problem = e.0;
        problem.path = Some(join(prefix, problem.path.as_deref().unwrap_or_default()));
        problem
    })
}

fn join(prefix: Option<&str>, path: &str) -> String {
    match prefix {
        None | Some("") => path.to_owned(),
        Some(prefix) if path.is_empty() => prefix.to_owned(),
        Some(prefix) if path.starts_with('[') => format!("{prefix}{path}"),
        Some(prefix) => format!("{prefix}.{path}"),
    }
}

/// The variant a whole number too large for `i64` is passed as when a [`Node`] is rebuilt from a
/// tree, which serde otherwise has no value for. An enum, not a map key, so no mapping a file
/// holds can be read as one.
const BIG_INT_VARIANT: &str = "r7::BigInt";

/// A big whole number's digits, offered to [`Node`]'s visitor as the variant above.
struct BigIntAccess<'a>(&'a str);

impl<'de> de::EnumAccess<'de> for BigIntAccess<'_> {
    type Error = BindError;
    type Variant = Self;

    fn variant_seed<V: de::DeserializeSeed<'de>>(self, seed: V) -> Result<(V::Value, Self), BindError> {
        let variant = seed.deserialize(BIG_INT_VARIANT.into_deserializer())?;
        Ok((variant, self))
    }
}

impl<'de> de::VariantAccess<'de> for BigIntAccess<'_> {
    type Error = BindError;

    fn unit_variant(self) -> Result<(), BindError> {
        Err(de::Error::custom("a big whole number has digits"))
    }

    fn newtype_variant_seed<T: de::DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, BindError> {
        seed.deserialize(self.0.into_deserializer())
    }

    fn tuple_variant<V: Visitor<'de>>(self, _len: usize, _visitor: V) -> Result<V::Value, BindError> {
        Err(de::Error::custom("a big whole number has digits"))
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        _fields: &'static [&'static str],
        _visitor: V,
    ) -> Result<V::Value, BindError> {
        Err(de::Error::custom("a big whole number has digits"))
    }
}

/// A value kept as the tree it was written as, for settings read later by whatever they name: a
/// filter's settings, a predicate's.
impl<'de> serde::Deserialize<'de> for Node {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NodeVisitor;

        impl<'de> Visitor<'de> for NodeVisitor {
            type Value = Node;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any value")
            }

            fn visit_unit<E>(self) -> Result<Node, E> {
                Ok(Node::Null)
            }

            fn visit_none<E>(self) -> Result<Node, E> {
                Ok(Node::Null)
            }

            fn visit_bool<E>(self, v: bool) -> Result<Node, E> {
                Ok(Node::Bool(v))
            }

            fn visit_i32<E>(self, v: i32) -> Result<Node, E> {
                Ok(Node::Int(v))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Node, E> {
                Ok(i32::try_from(v).map_or(Node::Long(v), Node::Int))
            }

            fn visit_str<E>(self, v: &str) -> Result<Node, E> {
                Ok(Node::Str(v.to_owned()))
            }

            fn visit_string<E>(self, v: String) -> Result<Node, E> {
                Ok(Node::Str(v))
            }

            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Node, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element()? {
                    items.push(item);
                }
                Ok(Node::Seq(items))
            }

            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Node, A::Error> {
                let mut entries: Vec<(String, Node)> = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    let value: Node = map.next_value()?;
                    entries.push((key, value));
                }
                Ok(Node::Map(entries))
            }

            fn visit_enum<A: de::EnumAccess<'de>>(self, data: A) -> Result<Node, A::Error> {
                let (variant, value): (String, _) = data.variant()?;
                if variant != BIG_INT_VARIANT {
                    return Err(de::Error::unknown_variant(&variant, &[BIG_INT_VARIANT]));
                }
                de::VariantAccess::newtype_variant::<String>(value).map(Node::BigInt)
            }

            fn visit_newtype_struct<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<Node, D::Error> {
                deserializer.deserialize_any(self)
            }
        }

        deserializer.deserialize_newtype_struct("r7::Node", NodeVisitor)
    }
}

/// A refusal while binding: one problem, with the path it happened at once it is known.
#[derive(Debug)]
pub struct BindError(ConfigProblem);

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0.path {
            Some(path) => write!(f, "{path}: {}", self.0.message),
            None => f.write_str(&self.0.message),
        }
    }
}

impl std::error::Error for BindError {}

impl de::Error for BindError {
    fn custom<M: fmt::Display>(msg: M) -> Self {
        BindError(ConfigProblem::new(None, msg.to_string()))
    }
}

/// A duration, written as a config file writes one (`5s`, `250ms`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConfigDuration(pub Duration);

/// A size in bytes, written as a config file writes one (`8kb`, `1024`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DataSize(pub u64);

/// An HTTP status code, from 100 to 599.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HttpStatus(pub u16);

const DURATION: &str = "r7::Duration";
const DATA_SIZE: &str = "r7::DataSize";
const HTTP_STATUS: &str = "r7::HttpStatus";

struct UnitVisitor;

impl<'de> Visitor<'de> for UnitVisitor {
    type Value = u128;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a value read by the r7 binder")
    }

    fn visit_u128<E: de::Error>(self, v: u128) -> Result<u128, E> {
        Ok(v)
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<u128, E> {
        Ok(u128::from(v))
    }
}

impl<'de> serde::Deserialize<'de> for ConfigDuration {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let nanos = deserializer.deserialize_newtype_struct(DURATION, UnitVisitor)?;
        let secs = u64::try_from(nanos / 1_000_000_000).map_err(de::Error::custom)?;
        Ok(ConfigDuration(Duration::new(secs, (nanos % 1_000_000_000) as u32)))
    }
}

impl<'de> serde::Deserialize<'de> for DataSize {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let bytes = deserializer.deserialize_newtype_struct(DATA_SIZE, UnitVisitor)?;
        Ok(DataSize(u64::try_from(bytes).map_err(de::Error::custom)?))
    }
}

impl<'de> serde::Deserialize<'de> for HttpStatus {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let code = deserializer.deserialize_newtype_struct(HTTP_STATUS, UnitVisitor)?;
        Ok(HttpStatus(u16::try_from(code).map_err(de::Error::custom)?))
    }
}

struct NodeDeserializer<'a> {
    node: &'a Node,
    root: &'a Node,
    steps: Vec<Step>,
}

impl<'a> NodeDeserializer<'a> {
    fn child(&self, node: &'a Node, step: Step) -> Self {
        let mut steps = self.steps.clone();
        steps.push(step);
        NodeDeserializer {
            node,
            root: self.root,
            steps,
        }
    }

    fn fail(&self, message: impl Into<String>) -> BindError {
        BindError(ConfigProblem::new(Some(path_of(Some(self.root), &self.steps)), message))
    }

    /// `e` at this node's path, unless a deeper one already placed it.
    fn place(&self, e: BindError) -> BindError {
        if e.0.path.is_some() { e } else { self.fail(e.0.message) }
    }

    fn mismatch(&self, expected: &str) -> BindError {
        self.fail(format!("expected {expected}, got {}", describe(self.node)))
    }

    /// The scalar as Jackson's `getString` gives it, or `None` for null, a list or a mapping.
    fn text(&self) -> Option<String> {
        match self.node {
            Node::Bool(b) => Some(b.to_string()),
            Node::Int(v) => Some(v.to_string()),
            Node::Long(v) => Some(v.to_string()),
            Node::BigInt(v) => Some(v.clone()),
            Node::Str(s) => Some(s.clone()),
            Node::Null | Node::Map(_) | Node::Seq(_) => None,
        }
    }

    /// A whole number written as one, or as text holding one, within `min..=max`.
    fn whole(&self, min: i128, max: i128) -> Result<i128, BindError> {
        let written = match self.node {
            Node::Int(_) | Node::Long(_) | Node::BigInt(_) => self.text().unwrap_or_default(),
            Node::Str(s) if is_whole(java_strip(s)) => java_strip(s).to_owned(),
            _ => return Err(self.mismatch("a whole number")),
        };
        let negative = written.starts_with('-');
        match written.parse::<i128>() {
            Ok(v) if v > max => Err(self.fail(format!("{written} is too large; the largest allowed is {max}"))),
            Ok(v) if v < min => Err(self.fail(format!("{written} is too small; the smallest allowed is {min}"))),
            Ok(v) => Ok(v),
            Err(_) if negative => Err(self.fail(format!("{written} is too small; the smallest allowed is {min}"))),
            Err(_) => Err(self.fail(format!("{written} is too large; the largest allowed is {max}"))),
        }
    }

    fn duration(&self) -> Result<u128, BindError> {
        let text = self.text().ok_or_else(|| self.mismatch("a duration such as 5s"))?;
        human_units::parse_duration(&text)
            .map(|d| d.as_nanos())
            .map_err(|e| self.fail(first_message(e)))
    }

    fn data_size(&self) -> Result<u128, BindError> {
        let text = self.text().ok_or_else(|| self.mismatch("a size such as 8kb"))?;
        human_units::parse_size(&text)
            .map(u128::from)
            .map_err(|e| self.fail(first_message(e)))
    }

    /// As Java's `HttpStatusDeserializer`, which reads the scalar's text with `Integer.parseInt`.
    fn http_status(&self) -> Result<u128, BindError> {
        let text = self.text().ok_or_else(|| self.mismatch("an HTTP status code"))?;
        if is_blank(&text) {
            return Err(self.fail("an HTTP status code cannot be empty"));
        }
        let code: i32 = java_parse_int(java_trim(&text))
            .ok_or_else(|| self.fail(format!("expected an HTTP status code, got '{text}'")))?;
        if !(100..=599).contains(&code) {
            return Err(self.fail(format!("an HTTP status code is from 100 to 599, but this is {code}")));
        }
        Ok(code as u128)
    }
}

/// What a node is, in the words of Java's `ConfigMessages.describe`.
fn describe(node: &Node) -> String {
    match node {
        Node::Null => "null".to_owned(),
        Node::Seq(_) => "a list".to_owned(),
        Node::Map(_) => "a mapping".to_owned(),
        Node::Bool(b) => b.to_string(),
        Node::Int(v) => format!("the number {v}"),
        Node::Long(v) => format!("the number {v}"),
        Node::BigInt(v) => format!("the number {v}"),
        Node::Str(s) => format!("'{s}'"),
    }
}

fn first_message(e: ConfigError) -> String {
    e.problems.into_iter().next().map(|p| p.message).unwrap_or_default()
}

/// `[-+]?[0-9]+`
fn is_whole(text: &str) -> bool {
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// `[-+]?([0-9]+(\.[0-9]*)?|\.[0-9]+)([eE][-+]?[0-9]+)?`
fn is_decimal(text: &str) -> bool {
    let rest = text.strip_prefix(['-', '+']).unwrap_or(text);
    let (mantissa, exponent) = match rest.find(['e', 'E']) {
        Some(i) => (&rest[..i], Some(&rest[i + 1..])),
        None => (rest, None),
    };
    let (whole, fraction) = match mantissa.split_once('.') {
        Some((w, f)) => (w, Some(f)),
        None => (mantissa, None),
    };
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let mantissa_ok = match fraction {
        None => !whole.is_empty() && digits(whole),
        Some(f) => digits(whole) && digits(f) && !(whole.is_empty() && f.is_empty()),
    };
    let exponent_ok = exponent.is_none_or(is_whole);
    mantissa_ok && exponent_ok
}

/// Java's `String.trim`: every character up to U+0020 removed from both ends.
fn java_trim(text: &str) -> &str {
    text.trim_matches(|c| c <= ' ')
}

/// Java's `Integer.parseInt`: an optional sign and decimal digits, within an `int`.
fn java_parse_int(text: &str) -> Option<i32> {
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// The message for a key that is not an option where it was written, as Java's
/// `ConfigMessages.unknownOption` words it.
pub fn unknown_option(name: &str, known: &[&str]) -> String {
    let mut options: Vec<&str> = known.to_vec();
    options.sort_unstable();
    if let Some(closest) = closest(name, &options) {
        return format!("unknown option '{name}'; did you mean '{closest}'?");
    }
    if options.is_empty() {
        return format!("unknown option '{name}'; there are no options here");
    }
    format!("unknown option '{name}'; the options here are {}", options.join(", "))
}

/// The candidate within edit distance 2 of `name` (case ignored), the nearest and the first of
/// those, or `None` when none is that close.
pub fn closest<'c>(name: &str, candidates: &[&'c str]) -> Option<&'c str> {
    let name = name.to_lowercase();
    let mut best = None;
    let mut best_distance = usize::MAX;
    for candidate in candidates {
        let distance = distance(&name, &candidate.to_lowercase());
        if distance < best_distance {
            best_distance = distance;
            best = Some(*candidate);
        }
    }
    best.filter(|_| best_distance <= 2)
}

/// Levenshtein distance over UTF-16 code units, as Java's `String.charAt` counts them.
fn distance(a: &str, b: &str) -> usize {
    let a: Vec<u16> = a.encode_utf16().collect();
    let b: Vec<u16> = b.encode_utf16().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current = vec![0; b.len() + 1];
    for i in 1..=a.len() {
        current[0] = i;
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            current[j] = (current[j - 1] + 1).min(previous[j] + 1).min(previous[j - 1] + cost);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()]
}

macro_rules! whole_number {
    ($method:ident, $visit:ident, $ty:ty) => {
        fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
            let value = self.whole(i128::from(<$ty>::MIN), i128::from(<$ty>::MAX))?;
            visitor.$visit(value as $ty).map_err(|e| self.place(e))
        }
    };
}

impl<'de, 'a> de::Deserializer<'de> for NodeDeserializer<'a> {
    type Error = BindError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        let result = match self.node {
            Node::Null => visitor.visit_unit(),
            Node::Bool(b) => visitor.visit_bool(*b),
            Node::Int(v) => visitor.visit_i32(*v),
            Node::Long(v) => visitor.visit_i64(*v),
            Node::BigInt(v) | Node::Str(v) => visitor.visit_str(v),
            Node::Map(_) => return self.deserialize_map(visitor),
            Node::Seq(_) => return self.deserialize_seq(visitor),
        };
        result.map_err(|e| self.place(e))
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        let value = match self.node {
            Node::Bool(b) => *b,
            Node::Str(s) if java_strip(s).eq_ignore_ascii_case("true") => true,
            Node::Str(s) if java_strip(s).eq_ignore_ascii_case("false") => false,
            _ => return Err(self.mismatch("true or false")),
        };
        visitor.visit_bool(value).map_err(|e| self.place(e))
    }

    whole_number!(deserialize_i8, visit_i8, i8);
    whole_number!(deserialize_i16, visit_i16, i16);
    whole_number!(deserialize_i32, visit_i32, i32);
    whole_number!(deserialize_i64, visit_i64, i64);
    whole_number!(deserialize_u8, visit_u8, u8);
    whole_number!(deserialize_u16, visit_u16, u16);
    whole_number!(deserialize_u32, visit_u32, u32);
    whole_number!(deserialize_u64, visit_u64, u64);

    fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        self.deserialize_f64(visitor)
    }

    fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        let written = match self.node {
            Node::Int(_) | Node::Long(_) | Node::BigInt(_) => self.text().unwrap_or_default(),
            Node::Str(s) => java_strip(s).to_owned(),
            _ => return Err(self.mismatch("a number")),
        };
        if !is_decimal(&written) {
            return Err(self.mismatch("a number"));
        }
        let value: f64 = written.parse().map_err(|_| self.mismatch("a number"))?;
        if value.is_infinite() {
            return Err(self.fail(format!("{written} is too large a number")));
        }
        visitor.visit_f64(value).map_err(|e| self.place(e))
    }

    fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        self.deserialize_str(visitor)
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        match self.text() {
            Some(text) => visitor.visit_string(text).map_err(|e| self.place(e)),
            None => Err(self.mismatch("text")),
        }
    }

    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        self.deserialize_str(visitor)
    }

    fn deserialize_bytes<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        self.deserialize_str(visitor)
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        self.deserialize_str(visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        match self.node {
            Node::Null => visitor.visit_none().map_err(|e| self.place(e)),
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        visitor.visit_unit().map_err(|e| self.place(e))
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(self, _name: &'static str, visitor: V) -> Result<V::Value, BindError> {
        self.deserialize_unit(visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, BindError> {
        let value = match name {
            DURATION => self.duration()?,
            DATA_SIZE => self.data_size()?,
            HTTP_STATUS => self.http_status()?,
            "r7::Node" => {
                return match self.node {
                    Node::BigInt(digits) => visitor
                        .visit_enum(BigIntAccess(digits))
                        .map_err(|e: BindError| self.place(e)),
                    _ => self.deserialize_any(visitor),
                };
            }
            _ => return visitor.visit_newtype_struct(self),
        };
        visitor.visit_u128(value).map_err(|e| self.place(e))
    }

    /// A list, or a lone value as a list of one (Jackson's `ACCEPT_SINGLE_VALUE_AS_ARRAY`), read
    /// at the lone value's own path.
    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        let items: Vec<NodeDeserializer<'a>> = match self.node {
            Node::Seq(items) => items
                .iter()
                .enumerate()
                .map(|(i, item)| self.child(item, Step::Index(i)))
                .collect(),
            _ => vec![NodeDeserializer {
                node: self.node,
                root: self.root,
                steps: self.steps.clone(),
            }],
        };
        let mut access = SeqAccess {
            items: items.into_iter(),
        };
        visitor.visit_seq(&mut access).map_err(|e| self.place(e))
    }

    fn deserialize_tuple<V: Visitor<'de>>(self, _len: usize, visitor: V) -> Result<V::Value, BindError> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, BindError> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        let Node::Map(entries) = self.node else {
            return Err(self.mismatch("a mapping"));
        };
        let mut access = MapAccess {
            parent: &self,
            entries: entries.iter(),
            value: None,
            fields: None,
        };
        visitor.visit_map(&mut access).map_err(|e| self.place(e))
    }

    /// A record: a mapping whose keys must each be one of `fields`, refused in file order.
    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, BindError> {
        let Node::Map(entries) = self.node else {
            return Err(self.mismatch("a mapping"));
        };
        let mut access = MapAccess {
            parent: &self,
            entries: entries.iter(),
            value: None,
            fields: Some(fields),
        };
        visitor.visit_map(&mut access).map_err(|e| self.place(e))
    }

    /// A constant by its name as the file must write it, never by a number.
    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, BindError> {
        if name == ROUTE_ENTRY {
            // As Java's RouteEntryDeserializer: a group when it names `group`, else a route
            let names_group = matches!(self.node, Node::Map(entries) if entries.iter().any(|(k, _)| k == "group"));
            return visitor.visit_enum(EntryAccess {
                variant: if names_group { "group" } else { "route" },
                de: self,
            });
        }
        match self.node {
            // Jackson tries the name again with `String.trim()`
            Node::Str(s) if variants.contains(&java_trim(s)) => visitor
                .visit_enum(java_trim(s).into_deserializer())
                .map_err(|e: BindError| self.place(e)),
            _ => Err(self.mismatch(&format!("one of {}", variants.join(", ")))),
        }
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        self.deserialize_str(visitor)
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        visitor.visit_unit()
    }
}

/// The serde name of an entry of `routes`, bound as its `group` or `route` variant by the keys
/// it names.
pub const ROUTE_ENTRY: &str = "r7::RouteEntry";

struct EntryAccess<'a> {
    variant: &'static str,
    de: NodeDeserializer<'a>,
}

impl<'de, 'a> de::EnumAccess<'de> for EntryAccess<'a> {
    type Error = BindError;
    type Variant = NodeDeserializer<'a>;

    fn variant_seed<S: DeserializeSeed<'de>>(self, seed: S) -> Result<(S::Value, Self::Variant), BindError> {
        let variant = seed.deserialize(self.variant.into_deserializer())?;
        Ok((variant, self.de))
    }
}

impl<'de> de::VariantAccess<'de> for NodeDeserializer<'_> {
    type Error = BindError;

    fn unit_variant(self) -> Result<(), BindError> {
        Ok(())
    }

    fn newtype_variant_seed<S: DeserializeSeed<'de>>(self, seed: S) -> Result<S::Value, BindError> {
        seed.deserialize(self)
    }

    fn tuple_variant<V: Visitor<'de>>(self, _len: usize, visitor: V) -> Result<V::Value, BindError> {
        de::Deserializer::deserialize_seq(self, visitor)
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, BindError> {
        de::Deserializer::deserialize_struct(self, "", fields, visitor)
    }
}

struct SeqAccess<'a> {
    items: std::vec::IntoIter<NodeDeserializer<'a>>,
}

impl<'de, 'a> de::SeqAccess<'de> for SeqAccess<'a> {
    type Error = BindError;

    fn next_element_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<Option<T::Value>, BindError> {
        match self.items.next() {
            Some(item) => {
                // A refusal with no place of its own, such as a custom one, is the entry's
                let at = NodeDeserializer {
                    node: item.node,
                    root: item.root,
                    steps: item.steps.clone(),
                };
                seed.deserialize(item).map(Some).map_err(|e| at.place(e))
            }
            None => Ok(None),
        }
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.items.len())
    }
}

struct MapAccess<'p, 'a> {
    parent: &'p NodeDeserializer<'a>,
    entries: std::slice::Iter<'a, (String, Node)>,
    value: Option<(&'a str, &'a Node)>,
    fields: Option<&'static [&'static str]>,
}

impl<'de, 'p, 'a> de::MapAccess<'de> for MapAccess<'p, 'a> {
    type Error = BindError;

    fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>, BindError> {
        let Some((key, value)) = self.entries.next() else {
            return Ok(None);
        };
        if let Some(fields) = self.fields
            && !fields.contains(&key.as_str())
        {
            let at = self.parent.child(value, Step::Key(key.clone()));
            return Err(at.fail(unknown_option(key, fields)));
        }
        self.value = Some((key, value));
        seed.deserialize(key.as_str().into_deserializer()).map(Some)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, BindError> {
        let (key, value) = self
            .value
            .take()
            .ok_or_else(|| self.parent.fail("a value without a key"))?;
        let at = self.parent.child(value, Step::Key(key.to_owned()));
        let placed = NodeDeserializer {
            node: at.node,
            root: at.root,
            steps: at.steps.clone(),
        };
        // A refusal with no place of its own, such as a custom one, is the value's
        seed.deserialize(at).map_err(|e| placed.place(e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_is_kept_as_the_tree_it_was_written_as() {
        let text = "z: [1, 5000000000, 99999999999999999999, -99999999999999999999]\na: {b: true, c: ~, d: x}\n";
        let tree = crate::yaml::parse(text).unwrap().root.unwrap();
        let kept: Node = bind(&tree).unwrap();
        assert_eq!(kept, tree);
    }

    #[test]
    fn a_value_read_on_its_own_is_placed_after_its_prefix() {
        #[derive(serde::Deserialize, Debug)]
        #[allow(dead_code)]
        struct Settings {
            names: Vec<String>,
            count: Option<i32>,
        }
        let tree = crate::yaml::parse("names: [a, [b]]\n").unwrap().root.unwrap();
        let problem = bind_value::<Settings>(&tree, Some("routes.api.filters[0].X")).unwrap_err();
        assert_eq!(problem.path.as_deref(), Some("routes.api.filters[0].X.names[1]"));
        let tree = crate::yaml::parse("count: x\n").unwrap().root.unwrap();
        let problem = bind_value::<Settings>(&tree, None).unwrap_err();
        assert_eq!(problem.path.as_deref(), Some("count"));
    }

    #[test]
    fn a_mapping_is_never_read_as_a_big_number() {
        let text = "a: {\"\\0r7::BigInt\": \"12\", b: 1}\nc: 99999999999999999999\n";
        let tree = crate::yaml::parse(text).unwrap().root.unwrap();
        let kept: Node = bind(&tree).unwrap();
        assert_eq!(kept, tree);
    }

    #[test]
    fn an_enum_name_is_trimmed_as_jackson_trims_it() {
        #[derive(serde::Deserialize, Debug, PartialEq)]
        #[allow(clippy::upper_case_acronyms)]
        enum Level {
            FULL,
        }
        #[derive(serde::Deserialize, Debug)]
        struct Settings {
            v: Level,
        }
        let tree = crate::yaml::parse("v: ' FULL '\n").unwrap().root.unwrap();
        assert_eq!(bind_value::<Settings>(&tree, None).unwrap().v, Level::FULL);
        let tree = crate::yaml::parse("v: full\n").unwrap().root.unwrap();
        assert!(bind_value::<Settings>(&tree, None).is_err());
    }

    #[test]
    fn a_blank_status_code_is_blank_as_java_counts_blank() {
        #[derive(serde::Deserialize, Debug)]
        #[allow(dead_code)]
        struct Settings {
            status: HttpStatus,
        }
        let message = |text: &str| {
            let tree = crate::yaml::parse(text).unwrap().root.unwrap();
            bind_value::<Settings>(&tree, None).unwrap_err().message
        };
        assert_eq!(message("status: \"\\u2003\"\n"), "an HTTP status code cannot be empty");
        assert_eq!(message("status: \"\\x1C\"\n"), "an HTTP status code cannot be empty");
        assert!(
            message("status: \"\\x01\"\n").starts_with("expected an HTTP status code, got '"),
            "{}",
            message("status: \"\\x01\"\n")
        );
        assert!(message("status: \"\\u00A0\"\n").starts_with("expected an HTTP status code, got '"));
    }

    #[test]
    fn decimals_as_java_reads_them() {
        for yes in ["1", "-1", "+1.5", "1.", ".5", "1e3", "1.5E-3", "0.0"] {
            assert!(is_decimal(yes), "{yes}");
        }
        for no in [
            "", ".", "-", "e3", "1e", "1.5.5", ".e3", "Infinity", "NaN", "0x1F", "1_000",
        ] {
            assert!(!is_decimal(no), "{no}");
        }
    }

    #[test]
    fn closest_option_within_two_edits() {
        assert_eq!(closest("nmae", &["count", "name"]), Some("name"));
        assert_eq!(closest("zzzz", &["count", "name"]), None);
        assert_eq!(
            unknown_option("a", &["name", "count"]),
            "unknown option 'a'; the options here are count, name"
        );
    }
}
