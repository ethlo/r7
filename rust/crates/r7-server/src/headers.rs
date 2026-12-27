//! Header lists as r7 keeps them: insertion order, names compared case-insensitively in ASCII,
//! as Java's `WireHeaders` does.
//!
//! A field read from the wire is kept as hyper's own name and value (shared, not copied) and
//! goes back out the same way; text a filter writes is kept as text. Values are read as
//! ISO-8859-1 text, one character per byte, as Java reads them.

use std::sync::Arc;

use http::{HeaderMap, HeaderName, HeaderValue};

/// A name as it came: hyper's (lower case, shared) or as a filter wrote it.
#[derive(Clone)]
enum Name {
    Wire(HeaderName),
    Text(String),
}

impl Name {
    fn as_str(&self) -> &str {
        match self {
            Self::Wire(name) => name.as_str(),
            Self::Text(name) => name,
        }
    }

    fn to_wire(&self) -> Option<HeaderName> {
        match self {
            Self::Wire(name) => Some(name.clone()),
            Self::Text(name) => HeaderName::from_bytes(name.as_bytes()).ok(),
        }
    }
}

/// A value: hyper's when it is visible ASCII (so its text is its bytes), else its text.
#[derive(Clone)]
enum Value {
    Wire(HeaderValue),
    Text(String),
}

impl Value {
    fn of(value: HeaderValue) -> Self {
        if value.to_str().is_ok() {
            Self::Wire(value)
        } else {
            Self::Text(value.as_bytes().iter().map(|&b| b as char).collect())
        }
    }

    fn as_str(&self) -> &str {
        match self {
            // Only ever holds a value to_str reads
            Self::Wire(value) => value.to_str().unwrap_or_default(),
            Self::Text(value) => value,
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

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|(n, v)| (n.as_str(), v.as_str()))
    }

    /// A field as hyper read it.
    pub fn add_wire(&mut self, name: HeaderName, value: HeaderValue) {
        self.edit().push((Name::Wire(name), Value::of(value)));
    }

    /// Every field of `other` whose name `keep` takes, after these.
    pub fn extend_from(&mut self, other: &Headers, mut keep: impl FnMut(&str) -> bool) {
        self.edit()
            .extend(other.entries.iter().filter(|(n, _)| keep(n.as_str())).cloned());
    }

    /// Writes every field to `map` in order, skipping names `skip` takes; `false` when a name
    /// or value cannot go on the wire (it is left out).
    pub fn write_to(&self, map: &mut HeaderMap, mut skip: impl FnMut(&str) -> bool) -> bool {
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

    pub fn add(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.edit().push((Name::Text(name.into()), Value::Text(value.into())));
    }

    /// Replaces every value of `name`: the first entry keeps its slot and its name as first
    /// written, later ones go; a new name goes last (`ArrayBackedPairStorage.putInternal`).
    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        match self.position(name) {
            Some(i) => {
                let entries = self.edit();
                entries[i].1 = Value::Text(value.into());
                let mut j = i + 1;
                while j < entries.len() {
                    if entries[j].0.as_str().eq_ignore_ascii_case(name) {
                        entries.remove(j);
                    } else {
                        j += 1;
                    }
                }
            }
            None => self
                .edit()
                .push((Name::Text(name.to_owned()), Value::Text(value.into()))),
        }
    }

    pub fn remove(&mut self, name: &str) {
        if self.contains(name) {
            self.edit().retain(|(n, _)| !n.as_str().eq_ignore_ascii_case(name));
        }
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&str, &str) -> bool) {
        self.edit().retain(|(n, v)| keep(n.as_str(), v.as_str()));
    }

    pub fn first(&self, name: &str) -> Option<&str> {
        self.position(name).map(|i| self.entries[i].1.as_str())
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

#[cfg(test)]
mod tests {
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
}
