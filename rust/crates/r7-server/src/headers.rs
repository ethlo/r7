//! Header lists as r7 keeps them, and the two orders headers leave the Java gateway in.
//!
//! r7's own list ([`Headers`]) keeps insertion order and compares names case-insensitively in
//! ASCII, as Java's `WireHeaders` does. Helidon's `HeadersImpl`, which the Java gateway parses
//! request heads into and writes response heads from, orders differently: the names it knows
//! (`HeaderNameEnum`) by their index, in their canonical case, then every other name in the
//! order of a `java.util.HashMap` keyed by the lower-case name. Both orders reach the wire, so
//! both are reproduced here.

/// Names Helidon knows, in `HeaderNameEnum` index order and canonical case (Helidon 27.0.3).
pub const KNOWN: [&str; 70] = [
    "Accept",
    "Accept-Encoding",
    "Accept-Language",
    "Accept-Datetime",
    "Access-Control-Allow-Credentials",
    "Access-Control-Allow-Headers",
    "Access-Control-Allow-Methods",
    "Access-Control-Allow-Origin",
    "Access-Control-Expose-Headers",
    "Access-Control-Max-Age",
    "Access-Control-Request-Headers",
    "Access-Control-Request-Method",
    "Authorization",
    "Cookie",
    "Expect",
    "Forwarded",
    "From",
    "Host",
    "If-Match",
    "If-Modified-Since",
    "If-None-Match",
    "If-Range",
    "If-Unmodified-Since",
    "Max-Forwards",
    "Origin",
    "Proxy-Authenticate",
    "Proxy-Authorization",
    "Range",
    "Referer",
    "Refresh",
    "TE",
    "User-Agent",
    "Via",
    "Accept-Patch",
    "Accept-Ranges",
    "Age",
    "Allow",
    "Alt-Svc",
    "Cache-Control",
    "Connection",
    "Content-Disposition",
    "Content-Encoding",
    "Content-Language",
    "Content-Length",
    "Content-Location",
    "Content-Range",
    "Content-Type",
    "Date",
    "ETag",
    "Expires",
    "Last-Modified",
    "Link",
    "Location",
    "Pragma",
    "Retry-After",
    "Server",
    "Set-Cookie",
    "Strict-Transport-Security",
    "Trailer",
    "Transfer-Encoding",
    "Upgrade",
    "Vary",
    "WWW-Authenticate",
    "X-Content-Type-Options",
    "X-Forwarded-For",
    "X-Forwarded-Host",
    "X-Forwarded-Port",
    "X-Forwarded-Prefix",
    "X-Forwarded-Proto",
    "X-HELIDON-CN",
];

/// The index of a name Helidon knows, compared case-insensitively.
pub fn known_index(name: &str) -> Option<usize> {
    KNOWN.iter().position(|k| k.eq_ignore_ascii_case(name))
}

/// A header list in insertion order, names compared case-insensitively (Java's `WireHeaders`).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Headers {
    entries: Vec<(String, String)>,
}

impl std::fmt::Debug for Headers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.entries.iter()).finish()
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

    pub fn add(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.entries.push((name.into(), value.into()));
    }

    /// Replaces every value of `name`: the first entry keeps its slot and its name as first
    /// written, later ones go; a new name goes last (`ArrayBackedPairStorage.putInternal`).
    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        match self.position(name) {
            Some(i) => {
                self.entries[i].1 = value.into();
                let mut j = i + 1;
                while j < self.entries.len() {
                    if self.entries[j].0.eq_ignore_ascii_case(name) {
                        self.entries.remove(j);
                    } else {
                        j += 1;
                    }
                }
            }
            None => self.entries.push((name.to_owned(), value.into())),
        }
    }

    pub fn remove(&mut self, name: &str) {
        self.entries.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&str, &str) -> bool) {
        self.entries.retain(|(n, v)| keep(n, v));
    }

    pub fn first(&self, name: &str) -> Option<&str> {
        self.position(name).map(|i| self.entries[i].1.as_str())
    }

    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.entries
            .iter()
            .filter(move |(n, _)| n.eq_ignore_ascii_case(name))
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

    fn position(&self, name: &str) -> Option<usize> {
        self.entries.iter().position(|(n, _)| n.eq_ignore_ascii_case(name))
    }
}

/// Java's `String.hashCode` over the name's UTF-16 units; header names are ASCII here.
fn java_hash(text: &str) -> i32 {
    text.encode_utf16()
        .fold(0i32, |h, unit| h.wrapping_mul(31).wrapping_add(unit as i32))
}

/// The bucket a `HashMap<HeaderName, _>` puts a lower-case name in: `HeaderNameImpl.hashCode` is
/// `Objects.hash(lowerCase)`, spread as `HashMap.hash` spreads it.
fn bucket(lower: &str, capacity: usize) -> usize {
    let h = 31i32.wrapping_add(java_hash(lower)) as u32;
    ((h ^ (h >> 16)) as usize) & (capacity - 1)
}

/// The table size a `HashMap` grown from the default 16 has after `entries` distinct keys.
fn capacity_for(entries: usize) -> usize {
    let mut capacity = 16;
    while entries > capacity * 3 / 4 {
        capacity *= 2;
    }
    capacity
}

/// One name as Helidon holds it: its case, then every value in the order added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub name: String,
    pub values: Vec<String>,
}

/// `headers` as Helidon's `HeadersImpl` iterates them after adding each in turn: known names by
/// index in canonical case, then the others in `HashMap` order, each name once with its values.
pub fn helidon_order<'a>(headers: impl IntoIterator<Item = (&'a str, &'a str)>) -> Vec<Group> {
    let mut known: Vec<Option<Vec<String>>> = vec![None; KNOWN.len()];
    // In first-insertion order; a bucket keeps its keys in insertion order across resizes
    let mut custom: Vec<(String, Group)> = Vec::new();
    for (name, value) in headers {
        if let Some(i) = known_index(name) {
            known[i].get_or_insert_with(Vec::new).push(value.to_owned());
            continue;
        }
        let lower = name.to_ascii_lowercase();
        match custom.iter_mut().find(|(l, _)| *l == lower) {
            Some((_, group)) => group.values.push(value.to_owned()),
            None => custom.push((
                lower,
                Group {
                    name: name.to_owned(),
                    values: vec![value.to_owned()],
                },
            )),
        }
    }
    let capacity = capacity_for(custom.len());
    let mut ordered: Vec<(usize, usize, Group)> = custom
        .into_iter()
        .enumerate()
        .map(|(i, (lower, group))| (bucket(&lower, capacity), i, group))
        .collect();
    ordered.sort_by_key(|(b, i, _)| (*b, *i));
    known
        .into_iter()
        .enumerate()
        .filter_map(|(i, values)| {
            values.map(|values| Group {
                name: KNOWN[i].to_owned(),
                values,
            })
        })
        .chain(ordered.into_iter().map(|(_, _, g)| g))
        .collect()
}

/// `helidon_order` flattened back into a list, as Java's `headersOf` copies Helidon's headers.
pub fn helidon_list<'a>(headers: impl IntoIterator<Item = (&'a str, &'a str)>) -> Headers {
    let mut list = Headers::new();
    for group in helidon_order(headers) {
        for value in group.values {
            list.add(group.name.clone(), value);
        }
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(input: &[&str]) -> Vec<String> {
        helidon_order(input.iter().map(|n| (*n, "v")))
            .into_iter()
            .map(|g| g.name)
            .collect()
    }

    // Orders a Java probe printed for Helidon 27.0.3's Http1HeadersParser
    #[test]
    fn names_come_out_in_helidons_order() {
        assert_eq!(
            names(&[
                "Host",
                "X-User-Name",
                "X_User_Name",
                "X-Forwarded-User",
                "Remote-User",
                "X-Auth-Request-User",
                "Connection"
            ]),
            [
                "Host",
                "Connection",
                "X-Forwarded-User",
                "X-User-Name",
                "Remote-User",
                "X_User_Name",
                "X-Auth-Request-User"
            ]
        );
        assert_eq!(
            names(&["X-B", "X-A", "X-C", "User-Agent", "Accept"]),
            ["Accept", "User-Agent", "X-A", "X-C", "X-B"]
        );
        assert_eq!(
            names(&["Zeta", "Alpha", "Mid", "X-1", "X-2", "X-3", "X-4"]),
            ["Alpha", "Mid", "X-1", "X-3", "X-2", "Zeta", "X-4"]
        );
    }

    #[test]
    fn a_name_keeps_its_first_case_and_gathers_its_values() {
        let groups = helidon_order([("X-Zed", "1"), ("vary", "a"), ("x-zed", "2"), ("Vary", "b")]);
        assert_eq!(
            groups,
            [
                Group {
                    name: "Vary".into(),
                    values: vec!["a".into(), "b".into()]
                },
                Group {
                    name: "X-Zed".into(),
                    values: vec!["1".into(), "2".into()]
                }
            ]
        );
    }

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
}
