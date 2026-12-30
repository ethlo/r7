//! Query parameters and cookies as the Java gateway reads and rewrites them
//! (`BlockingGatewayRequest.Query`, `HeaderCookies` and `RepeatedValues`).

use r7_config::percent;

use crate::filters::encode_query_value;
use crate::headers::Headers;

/// One `name=value` of a query: as it arrived or was encoded, and decoded.
#[derive(Debug, Clone)]
struct Pair {
    written: String,
    name: String,
    value: String,
}

/// The query of a request. Each pair is sent on as it arrived, but for those a filter changes.
#[derive(Debug, Clone, Default)]
pub struct Query {
    /// Kept when it is unchanged, `&&` and all
    raw: String,
    pairs: Vec<Pair>,
    changed: bool,
}

impl Query {
    pub fn parse(raw: &str) -> Self {
        let pairs = raw
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                Pair {
                    written: pair.to_owned(),
                    name: percent::decode_query(name.as_bytes()),
                    value: percent::decode_query(value.as_bytes()),
                }
            })
            .collect();
        Self {
            raw: raw.to_owned(),
            pairs,
            changed: false,
        }
    }

    /// As it arrived, undecoded
    pub fn raw(&self) -> &str {
        &self.raw
    }

    pub fn get_first(&self, name: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|pair| pair.name == name)
            .map(|pair| pair.value.as_str())
    }

    pub fn get_all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.pairs
            .iter()
            .filter(move |pair| pair.name == name)
            .map(|pair| pair.value.as_str())
    }

    pub fn contains(&self, name: &str) -> bool {
        self.get_first(name).is_some()
    }

    pub fn add(&mut self, name: &str, value: &str) {
        self.pairs.push(Pair {
            written: format!("{}={}", encode_query_value(name), encode_query_value(value)),
            name: name.to_owned(),
            value: value.to_owned(),
        });
        self.changed = true;
    }

    pub fn set(&mut self, name: &str, value: &str) {
        self.remove(name);
        self.add(name, value);
    }

    pub fn remove(&mut self, name: &str) {
        let before = self.pairs.len();
        self.pairs.retain(|pair| pair.name != name);
        self.changed |= self.pairs.len() != before;
    }

    pub fn changed(&self) -> bool {
        self.changed
    }

    /// The query as it goes upstream.
    pub fn to_query_string(&self) -> String {
        if !self.changed {
            return self.raw.clone();
        }
        let written: Vec<&str> = self.pairs.iter().map(|pair| pair.written.as_str()).collect();
        written.join("&")
    }
}

/// Java's `String.trim()`.
pub fn java_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c <= ' ')
}

/// The cookies of the `Cookie` lines (`HeaderCookies.parse`).
pub fn cookies(headers: &Headers) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in headers.all("Cookie") {
        for pair in line.split(';') {
            if let Some(eq) = pair.find('=')
                && eq > 0
            {
                out.push((java_trim(&pair[..eq]).to_owned(), java_trim(&pair[eq + 1..]).to_owned()));
            }
        }
    }
    out
}

pub fn cookie<'a>(all: &'a [(String, String)], name: &str) -> Option<&'a str> {
    all.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
}

fn write_cookies(headers: &mut Headers, all: &[(String, String)]) {
    headers.remove("Cookie");
    if !all.is_empty() {
        let line = all
            .iter()
            .map(|(n, v)| format!("{n}={v}"))
            .collect::<Vec<_>>()
            .join("; ");
        headers.set("Cookie", line);
    }
}

/// `HeaderCookies.set`.
pub fn set_cookie(headers: &mut Headers, name: &str, value: &str) {
    let mut all = cookies(headers);
    all.retain(|(n, _)| n != name);
    all.push((name.to_owned(), value.to_owned()));
    write_cookies(headers, &all);
}

/// `HeaderCookies.remove`.
pub fn remove_cookie(headers: &mut Headers, name: &str) {
    let mut all = cookies(headers);
    let before = all.len();
    all.retain(|(n, _)| n != name);
    if all.len() != before {
        write_cookies(headers, &all);
    }
}

fn is_space(c: u8) -> bool {
    c == b' ' || c == b'\t'
}

/// Every cookie named `name`, on every `Cookie` line, read as `RepeatedValues.cookieCheck` reads
/// them (surrounding quotes dropped); `test` must hold for each, and there must be one.
pub fn all_cookies(headers: &Headers, name: &str, mut test: impl FnMut(&str) -> bool) -> bool {
    let mut any = false;
    for line in headers.all("Cookie") {
        let b = line.as_bytes();
        let mut pos = 0;
        while pos < b.len() {
            let end = line[pos..].find(';').map_or(b.len(), |i| pos + i);
            let mut start = pos;
            while start < end && is_space(b[start]) {
                start += 1;
            }
            if let Some(eq) = line[start..end].find('=').map(|i| start + i) {
                let mut name_end = eq;
                while name_end > start && is_space(b[name_end - 1]) {
                    name_end -= 1;
                }
                if &line[start..name_end] == name {
                    let (mut vs, mut ve) = (eq + 1, end);
                    while vs < ve && is_space(b[vs]) {
                        vs += 1;
                    }
                    while ve > vs && is_space(b[ve - 1]) {
                        ve -= 1;
                    }
                    if ve - vs >= 2 && b[vs] == b'"' && b[ve - 1] == b'"' {
                        vs += 1;
                        ve -= 1;
                    }
                    if !test(&line[vs..ve]) {
                        return false;
                    }
                    any = true;
                }
            }
            pos = end + 1;
        }
    }
    any
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rewrite_leaves_the_other_parameters_as_they_arrived() {
        let mut q = Query::parse("sig=a%20b~(c)+%2f&empty=&flag&drop=1");
        q.remove("drop");
        q.add("næme", "");
        assert_eq!(q.to_query_string(), "sig=a%20b~(c)+%2f&empty=&flag&n%C3%A6me=");
    }

    #[test]
    fn queries_parse_and_rewrite() {
        let mut q = Query::parse("a=1&&b&a=2&c=%zz");
        assert_eq!(q.get_all("a").collect::<Vec<_>>(), ["1", "2"]);
        assert_eq!(q.get_first("b"), Some(""));
        assert_eq!(q.get_first("c"), Some("%zz"));
        assert_eq!(q.to_query_string(), "a=1&&b&a=2&c=%zz");
        q.set("a", "x y&z");
        assert_eq!(q.to_query_string(), "b&c=%zz&a=x%20y%26z");
    }

    #[test]
    fn cookies_read_as_java_reads_them() {
        let mut h = Headers::new();
        h.add("Cookie", "a=1; b = \"2\" ;c");
        h.add("Cookie", "a=1");
        assert_eq!(
            cookies(&h),
            [
                ("a".into(), "1".into()),
                ("b".into(), "\"2\"".into()),
                ("a".into(), "1".into())
            ]
        );
        assert!(all_cookies(&h, "a", |v| v == "1"));
        assert!(all_cookies(&h, "b", |v| v == "2"));
        assert!(!all_cookies(&h, "c", |_| true));
        set_cookie(&mut h, "b", "3");
        assert_eq!(h.first("Cookie"), Some("a=1; a=1; b=3"));
    }
}
