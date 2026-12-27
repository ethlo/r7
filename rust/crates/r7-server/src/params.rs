//! Query parameters and cookies as the Java gateway reads and rewrites them
//! (`BlockingGatewayRequest.Query`, `HeaderCookies` and `RepeatedValues`).

use crate::headers::Headers;

/// `URLDecoder.decode(s, UTF_8)`: `+` is a space, runs of `%XX` are UTF-8 (malformed bytes become
/// U+FFFD); `None` where Java throws (a `%` without two hex digits after it).
pub fn url_decode(s: &str) -> Option<String> {
    if !s.contains(['%', '+']) {
        return Some(s.to_owned());
    }
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(' ');
                i += 1;
            }
            b'%' => {
                let mut run = Vec::new();
                while i < bytes.len() && bytes[i] == b'%' {
                    let hex = s.get(i + 1..i + 3)?;
                    // `Integer.parseInt(s, i + 1, i + 3, 16)`, which takes a sign
                    run.push(u8::from_str_radix(hex, 16).ok()?);
                    i += 3;
                }
                out.push_str(&String::from_utf8_lossy(&run));
            }
            _ => {
                let next = s[i..].find(['%', '+']).map_or(s.len(), |n| i + n);
                out.push_str(&s[i..next]);
                i = next;
            }
        }
    }
    Some(out)
}

/// `URLEncoder.encode(s, UTF_8)`.
pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '*' | '_') {
            out.push(c);
        } else if c == ' ' {
            out.push('+');
        } else {
            let mut buf = [0u8; 4];
            for b in c.encode_utf8(&mut buf).bytes() {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

/// The query of a request, decoded into pairs, and written back only once changed.
#[derive(Debug, Clone, Default)]
pub struct Query {
    raw: String,
    pairs: Vec<(String, String)>,
    changed: bool,
}

impl Query {
    pub fn parse(raw: &str) -> Self {
        let decode = |s: &str| url_decode(s).unwrap_or_else(|| s.to_owned());
        let pairs = raw
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|part| match part.find('=') {
                Some(eq) => (decode(&part[..eq]), decode(&part[eq + 1..])),
                None => (decode(part), String::new()),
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
        self.pairs.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    pub fn get_all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.pairs
            .iter()
            .filter(move |(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn contains(&self, name: &str) -> bool {
        self.get_first(name).is_some()
    }

    pub fn add(&mut self, name: &str, value: &str) {
        self.pairs.push((name.to_owned(), value.to_owned()));
        self.changed = true;
    }

    pub fn set(&mut self, name: &str, value: &str) {
        self.remove(name);
        self.add(name, value);
    }

    pub fn remove(&mut self, name: &str) {
        let before = self.pairs.len();
        self.pairs.retain(|(n, _)| n != name);
        self.changed |= self.pairs.len() != before;
    }

    pub fn changed(&self) -> bool {
        self.changed
    }

    /// The query as it goes upstream: as received until changed, then re-encoded.
    pub fn to_query_string(&self) -> String {
        if !self.changed {
            return self.raw.clone();
        }
        let mut out = String::new();
        for (name, value) in &self.pairs {
            if !out.is_empty() {
                out.push('&');
            }
            out.push_str(&url_encode(name));
            if !value.is_empty() {
                out.push('=');
                out.push_str(&url_encode(value));
            }
        }
        out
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
    fn urls_decode_and_encode_as_java_does() {
        assert_eq!(url_decode("a+b%20c%C3%A6").as_deref(), Some("a b cæ"));
        assert_eq!(url_decode("%FF").as_deref(), Some("\u{FFFD}"));
        assert_eq!(url_decode("100%"), None);
        assert_eq!(url_decode("%zz"), None);
        assert_eq!(url_encode("a b&c=æ*~"), "a+b%26c%3D%C3%A6*%7E");
    }

    #[test]
    fn queries_parse_and_rewrite() {
        let mut q = Query::parse("a=1&&b&a=2&c=%zz");
        assert_eq!(q.get_all("a").collect::<Vec<_>>(), ["1", "2"]);
        assert_eq!(q.get_first("b"), Some(""));
        assert_eq!(q.get_first("c"), Some("%zz"));
        assert_eq!(q.to_query_string(), "a=1&&b&a=2&c=%zz");
        q.set("a", "x y");
        assert_eq!(q.to_query_string(), "b&c=%25zz&a=x+y");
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
