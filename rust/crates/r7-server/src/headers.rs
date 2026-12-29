//! Header lists as r7 keeps them: insertion order, names compared case-insensitively in ASCII,
//! as Java's `WireHeaders` does.
//!
//! A field read from the wire is kept as hyper's own name and value (shared, not copied) and
//! goes back out the same way; text a filter writes is kept as text. Values are read as
//! ISO-8859-1 text, one character per byte, as Java reads them.

use std::sync::Arc;

use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue};

/// A name r7 writes itself: its text as filters and the journal read it, and its wire form,
/// made once rather than parsed (and, for a name not in the standard list, allocated) every
/// time it goes out.
pub struct Fixed {
    text: &'static str,
    wire: HeaderName,
}

macro_rules! fixed {
    ($($id:ident = $text:literal, $wire:expr;)*) => {
        $(pub static $id: Fixed = Fixed { text: $text, wire: $wire };)*

        /// The fixed name written exactly as `text`, if there is one.
        fn fixed(text: &str) -> Option<&'static Fixed> {
            match text {
                $($text => Some(&$id),)*
                _ => None,
            }
        }
    };
}

fixed! {
    HOST = "Host", http::header::HOST;
    CONTENT_LENGTH = "Content-Length", http::header::CONTENT_LENGTH;
    CONTENT_TYPE = "Content-Type", http::header::CONTENT_TYPE;
    TRANSFER_ENCODING = "Transfer-Encoding", http::header::TRANSFER_ENCODING;
    CONNECTION = "Connection", http::header::CONNECTION;
    SET_COOKIE = "Set-Cookie", http::header::SET_COOKIE;
    AUTHORIZATION = "Authorization", http::header::AUTHORIZATION;
    VARY = "Vary", http::header::VARY;
    X_CONTENT_TYPE_OPTIONS = "X-Content-Type-Options", http::header::X_CONTENT_TYPE_OPTIONS;
    X_FORWARDED_FOR = "X-Forwarded-For", HeaderName::from_static("x-forwarded-for");
    X_FORWARDED_HOST = "X-Forwarded-Host", HeaderName::from_static("x-forwarded-host");
    X_FORWARDED_PROTO = "X-Forwarded-Proto", HeaderName::from_static("x-forwarded-proto");
    X_FORWARDED_SERVER = "X-Forwarded-Server", HeaderName::from_static("x-forwarded-server");
    X_FORWARDED_PORT = "X-Forwarded-Port", HeaderName::from_static("x-forwarded-port");
    X_CORRELATION_ID = "X-Correlation-Id", HeaderName::from_static("x-correlation-id");
}

/// A name as it came: hyper's (lower case, shared), one of r7's own, or as a filter wrote it.
#[derive(Clone)]
enum Name {
    Wire(HeaderName),
    Fixed(&'static Fixed),
    Text(String),
}

impl Name {
    fn of(text: &str) -> Self {
        match fixed(text) {
            Some(fixed) => Self::Fixed(fixed),
            None => Self::Text(text.to_owned()),
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Self::Wire(name) => name.as_str(),
            Self::Fixed(fixed) => fixed.text,
            Self::Text(name) => name,
        }
    }

    fn to_wire(&self) -> Option<HeaderName> {
        match self {
            Self::Wire(name) => Some(name.clone()),
            Self::Fixed(fixed) => Some(fixed.wire.clone()),
            Self::Text(name) => HeaderName::from_bytes(name.as_bytes()).ok(),
        }
    }

    fn into_wire(self) -> Option<HeaderName> {
        match self {
            Self::Wire(name) => Some(name),
            other => other.to_wire(),
        }
    }
}

/// Whether `HeaderValue::to_str` reads these bytes: visible ASCII and tabs.
fn visible_ascii(bytes: &[u8]) -> bool {
    // No early return, so that the loop vectorizes
    let mut bad = false;
    for &b in bytes {
        bad |= !(b == b'\t' || (b' '..0x7f).contains(&b));
    }
    !bad
}

/// A value: hyper's when it is visible ASCII (so its text is its bytes), else its text.
#[derive(Clone)]
enum Value {
    Wire(HeaderValue),
    Text(String),
}

impl Value {
    fn of(value: HeaderValue) -> Self {
        // A field value holds no control character but a tab (http's constructors and hyper's
        // parser both refuse them), so `to_str` reads it exactly when it is ASCII: a check made
        // a word at a time, not a byte
        if value.as_bytes().is_ascii() {
            Self::Wire(value)
        } else {
            Self::Text(value.as_bytes().iter().map(|&b| b as char).collect())
        }
    }

    /// Text a filter or r7 wrote. Visible ASCII, which nearly all of it is, is kept as the
    /// value it goes out as, its bytes taken over rather than copied: it is then not converted
    /// again each time the headers are written.
    fn text(text: String) -> Self {
        if !visible_ascii(text.as_bytes()) {
            return Self::Text(text);
        }
        match HeaderValue::from_maybe_shared(Bytes::from(text)) {
            Ok(value) => Self::Wire(value),
            // Every visible ASCII byte is a field value byte (RFC 9110 §5.5)
            Err(_) => Self::Text(String::new()),
        }
    }

    fn as_str(&self) -> &str {
        match self {
            // Only ever holds a value to_str reads
            Self::Wire(value) => value.to_str().unwrap_or_default(),
            Self::Text(value) => value,
        }
    }

    /// Its length in characters, as Java counts text read one character per byte.
    fn units(&self) -> usize {
        match self {
            // Visible ASCII: a character per byte
            Self::Wire(value) => value.len(),
            Self::Text(text) if text.is_ascii() => text.len(),
            Self::Text(text) => text.chars().count(),
        }
    }

    fn to_wire(&self) -> Option<HeaderValue> {
        match self {
            Self::Wire(value) => Some(value.clone()),
            Self::Text(value) => {
                let bytes = crate::upstream::latin1_bytes(value)?;
                HeaderValue::from_bytes(&bytes).ok()
            }
        }
    }

    fn into_wire(self) -> Option<HeaderValue> {
        match self {
            Self::Wire(value) => Some(value),
            other => other.to_wire(),
        }
    }
}

/// A copy shares the list until one of the two changes: the journal keeps several sets of an
/// exchange that are mostly never touched again.
#[derive(Clone, Default)]
pub struct Headers {
    entries: Arc<Vec<(Name, Value)>>,
}

impl PartialEq for Headers {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}

impl Eq for Headers {}

impl std::fmt::Debug for Headers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl Headers {
    pub fn new() -> Self {
        Self::default()
    }

    /// Room for `capacity` fields before the list grows.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Arc::new(Vec::with_capacity(capacity)),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The characters the fields take as header lines, `name: value` and a line end each.
    pub fn field_units(&self) -> usize {
        self.entries
            .iter()
            .map(|(name, value)| name.as_str().len() + 2 + value.units() + 2)
            .sum()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|(n, v)| (n.as_str(), v.as_str()))
    }

    /// Every field's name, in order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|(n, _)| n.as_str())
    }

    /// A field as hyper read it.
    pub fn add_wire(&mut self, name: HeaderName, value: HeaderValue) {
        self.edit().push((Name::Wire(name), Value::of(value)));
    }

    /// One of r7's own fields, its value already in wire form.
    pub fn add_fixed(&mut self, name: &'static Fixed, value: HeaderValue) {
        self.edit().push((Name::Fixed(name), Value::of(value)));
    }

    /// One of r7's own fields, its value as text.
    pub fn add_fixed_text(&mut self, name: &'static Fixed, value: String) {
        self.edit().push((Name::Fixed(name), Value::text(value)));
    }

    /// Every field of `other` whose name `keep` takes, after these.
    pub fn extend_from(&mut self, other: &Headers, mut keep: impl FnMut(&str) -> bool) {
        self.edit()
            .extend(other.entries.iter().filter(|(n, _)| keep(n.as_str())).cloned());
    }

    /// Writes every field to `map` in order, skipping names `skip` takes; `false` when a name
    /// or value cannot go on the wire (it is left out).
    pub fn write_to(&self, map: &mut HeaderMap, mut skip: impl FnMut(&str) -> bool) -> bool {
        // Sized once: grown field by field, the map rehashes several times
        map.reserve(self.entries.len());
        let mut all = true;
        for (name, value) in self.entries.iter() {
            if skip(name.as_str()) {
                continue;
            }
            match (name.to_wire(), value.to_wire()) {
                (Some(name), Some(value)) => {
                    map.append(name, value);
                }
                _ => all = false,
            }
        }
        all
    }

    /// As `write_to`, moving the fields rather than copying them when no other copy of this
    /// list is left.
    pub fn into_map(self, map: &mut HeaderMap, mut skip: impl FnMut(&str) -> bool) -> bool {
        let entries = match Arc::try_unwrap(self.entries) {
            Ok(entries) => entries,
            Err(entries) => return Self { entries }.write_to(map, skip),
        };
        map.reserve(entries.len());
        let mut all = true;
        for (name, value) in entries {
            if skip(name.as_str()) {
                continue;
            }
            match (name.into_wire(), value.into_wire()) {
                (Some(name), Some(value)) => {
                    map.append(name, value);
                }
                _ => all = false,
            }
        }
        all
    }

    pub fn add(&mut self, name: impl AsRef<str>, value: impl Into<String>) {
        self.edit().push((Name::of(name.as_ref()), Value::text(value.into())));
    }

    /// Replaces every value of `name`: the first entry keeps its slot and its name as first
    /// written, later ones go; a new name goes last (`ArrayBackedPairStorage.putInternal`).
    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        self.set_entry(name, || Name::of(name), Value::text(value.into()));
    }

    /// As `set`, for one of r7's own names and a value made for the wire.
    pub fn set_fixed(&mut self, name: &'static Fixed, value: HeaderValue) {
        self.set_entry(name.text, || Name::Fixed(name), Value::of(value));
    }

    fn set_entry(&mut self, name: &str, new_name: impl FnOnce() -> Name, value: Value) {
        match self.position(name) {
            Some(i) => {
                let entries = self.edit();
                entries[i].1 = value;
                let mut j = i + 1;
                while j < entries.len() {
                    if entries[j].0.as_str().eq_ignore_ascii_case(name) {
                        entries.remove(j);
                    } else {
                        j += 1;
                    }
                }
            }
            None => self.edit().push((new_name(), value)),
        }
    }

    pub fn remove(&mut self, name: &str) {
        if self.contains(name) {
            self.edit().retain(|(n, _)| !n.as_str().eq_ignore_ascii_case(name));
        }
    }

    /// Removes every header a backend may read as `name`: any case, and `_` for `-`.
    pub fn remove_every_spelling(&mut self, name: &str) {
        if self.entries.iter().any(|(n, _)| same_for_a_backend(n.as_str(), name)) {
            self.retain(|n| !same_for_a_backend(n, name));
        }
    }

    /// As `set`, leaving no other header a backend may read as `name`.
    pub fn set_only_spelling(&mut self, name: &str, value: impl Into<String>) {
        let other = |n: &str| !n.eq_ignore_ascii_case(name) && same_for_a_backend(n, name);
        if self.entries.iter().any(|(n, _)| other(n.as_str())) {
            self.retain(|n| !other(n));
        }
        self.set(name, value);
    }

    /// Keeps the fields whose name `keep` takes.
    pub fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.edit().retain(|(n, _)| keep(n.as_str()));
    }

    pub fn first(&self, name: &str) -> Option<&str> {
        self.position(name).map(|i| self.entries[i].1.as_str())
    }

    /// The first value of `name` as it goes out: shared with this list when it came from the
    /// wire. `None` when there is none, or it cannot go out.
    pub fn first_value(&self, name: &str) -> Option<HeaderValue> {
        self.position(name).and_then(|i| self.entries[i].1.to_wire())
    }

    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.entries
            .iter()
            .filter(move |(n, _)| n.as_str().eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn contains(&self, name: &str) -> bool {
        self.position(name).is_some()
    }

    /// Whether any value of `name`, split at commas and trimmed, is `token` in any case.
    pub fn contains_token(&self, name: &str, token: &str) -> bool {
        self.all(name)
            .any(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case(token)))
    }

    fn edit(&mut self) -> &mut Vec<(Name, Value)> {
        Arc::make_mut(&mut self.entries)
    }

    fn position(&self, name: &str) -> Option<usize> {
        self.entries
            .iter()
            .position(|(n, _)| n.as_str().eq_ignore_ascii_case(name))
    }
}

/// A header name as a backend may read it: case-insensitive, `_` and `-` the same. Many servers
/// (CGI, and frameworks that map headers to variables) cannot tell `X-User` from `X_User`, so a
/// header r7 strips is stripped in every such spelling, or a client sends the other one.
pub fn canonical_name(name: &str) -> String {
    name.to_ascii_lowercase().replace('_', "-")
}

/// Whether a backend may read `a` and `b` as one header; [`canonical_name`] without allocating.
pub fn same_for_a_backend(a: &str, b: &str) -> bool {
    let fold = |c: u8| if c == b'_' { b'-' } else { c.to_ascii_lowercase() };
    a.len() == b.len() && a.bytes().zip(b.bytes()).all(|(x, y)| fold(x) == fold(y))
}

#[cfg(test)]
mod tests {

    #[test]
    fn every_spelling_a_backend_reads_as_one_is_removed() {
        let mut headers = Headers::default();
        for name in ["X-Tenant", "x_tenant", "X_TENANT", "X-Tenants", "Accept"] {
            headers.add(name, "v");
        }
        headers.remove_every_spelling("x-tenant");
        let left: Vec<_> = headers.iter().map(|(n, _)| n).collect();
        assert_eq!(left, ["X-Tenants", "Accept"]);
        for name in ["X_Tenant", "x-tenant"] {
            headers.add(name, "v");
        }
        headers.set_only_spelling("X-Tenant", "set");
        let left: Vec<_> = headers.iter().collect();
        assert_eq!(left, [("X-Tenants", "v"), ("Accept", "v"), ("x-tenant", "set")]);
        assert!(same_for_a_backend("X_User_Id", "x-user-id"));
        assert!(!same_for_a_backend("X-User", "X-Users"));
        assert_eq!(canonical_name("X_User_Id"), "x-user-id");
    }
    use super::*;

    #[test]
    fn set_keeps_the_first_slot() {
        let mut h = Headers::new();
        h.add("A", "1");
        h.add("B", "2");
        h.add("a", "3");
        h.set("a", "4");
        assert_eq!(h.iter().collect::<Vec<_>>(), [("A", "4"), ("B", "2")]);
        assert!(h.contains_token("b", "2"));
    }

    #[test]
    fn wire_fields_read_as_latin1_text_and_go_back_as_they_came() {
        let mut h = Headers::new();
        h.add_wire(HeaderName::from_static("x-a"), HeaderValue::from_static("plain"));
        h.add_wire(
            HeaderName::from_static("x-b"),
            HeaderValue::from_bytes(b"caf\xe9").unwrap(),
        );
        h.add("X-C", "caf\u{e9}");
        h.add("X-D", "\u{20ac}");
        assert_eq!(
            h.iter().collect::<Vec<_>>(),
            [
                ("x-a", "plain"),
                ("x-b", "caf\u{e9}"),
                ("X-C", "caf\u{e9}"),
                ("X-D", "\u{20ac}")
            ]
        );
        let mut map = HeaderMap::new();
        assert!(
            !h.write_to(&mut map, |_| false),
            "a character past U+00FF cannot go out"
        );
        assert_eq!(map.get("x-b").unwrap().as_bytes(), b"caf\xe9");
        assert_eq!(map.get("x-c").unwrap().as_bytes(), b"caf\xe9");
        assert!(map.get("x-d").is_none());
        let mut copy = Headers::new();
        copy.extend_from(&h, |n| n != "x-a");
        assert_eq!(copy.len(), 3);
    }

    #[test]
    fn moved_or_shared_the_map_is_the_same() {
        let mut h = Headers::new();
        h.add_wire(HeaderName::from_static("x-a"), HeaderValue::from_static("1"));
        h.add("X-B", "caf\u{e9}");
        h.add("X-Skip", "s");
        h.add("x-a", "2");
        let mut copied = HeaderMap::new();
        assert!(h.write_to(&mut copied, |n| n == "X-Skip"));
        let mut shared = HeaderMap::new();
        let kept = h.clone();
        assert!(h.into_map(&mut shared, |n| n == "X-Skip"));
        let mut moved = HeaderMap::new();
        assert!(kept.into_map(&mut moved, |n| n == "X-Skip"));
        assert_eq!(copied, shared);
        assert_eq!(copied, moved);
        assert_eq!(moved.get_all("x-a").iter().collect::<Vec<_>>(), ["1", "2"]);
        assert_eq!(moved.get("x-b").unwrap().as_bytes(), b"caf\xe9");
        assert!(!moved.contains_key("x-skip"));
    }
}
