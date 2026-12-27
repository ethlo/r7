//! Reading a request head as the Java gateway's server (Helidon 27's `Http1Prologue`,
//! `Http1HeadersParser` and `Http1Connection`) reads it: what it refuses, with which status,
//! and the header list it hands r7.

use crate::headers::{Headers, helidon_list, known_index};

/// Limits on a request head: Java gives both Helidon limits `limits.max_header_size`.
#[derive(Debug, Clone, Copy)]
pub struct HeadLimits {
    pub max_prologue: usize,
    pub max_headers: usize,
}

/// A request head as r7 sees it.
#[derive(Debug, Clone)]
pub struct RequestHead {
    pub method: String,
    /// The path part of the target as written (absolute form included), US-ASCII decoded.
    pub raw_path: String,
    /// The query as written, without `?`; empty when there is none.
    pub query: String,
    pub headers: Headers,
    /// Bytes the head took, both line ends included.
    pub length: usize,
}

/// Why a head is not handed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadError {
    /// More bytes are needed.
    Incomplete,
    /// Answered with this status, an empty body and `Connection: close`.
    Refuse(u16),
}

fn refuse<T>(status: u16) -> Result<T, HeadError> {
    Err(HeadError::Refuse(status))
}

/// RFC 9110 `tchar`.
pub fn is_token_char(c: u8) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
        )
}

pub fn is_token(text: &[u8]) -> bool {
    !text.is_empty() && text.iter().all(|&c| is_token_char(c))
}

/// Bytes as Java's US-ASCII decoder reads them: anything above 0x7f becomes U+FFFD.
fn ascii(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| if b < 0x80 { b as char } else { '\u{FFFD}' })
        .collect()
}

/// Bytes as ISO-8859-1, as Helidon decodes header values.
pub fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

/// Where the line starting at `from` ends: the index of its CR, `Err` when an LF comes without
/// one, `Ok(None)` when no line end has arrived yet.
fn line_end(buf: &[u8], from: usize) -> Result<Option<usize>, ()> {
    match buf[from..].iter().position(|&b| b == b'\n') {
        Some(lf) if lf > 0 && buf[from + lf - 1] == b'\r' => Ok(Some(from + lf - 1)),
        Some(_) => Err(()),
        None => Ok(None),
    }
}

/// Parses the head at the start of `buf`.
pub fn parse(buf: &[u8], limits: HeadLimits) -> Result<RequestHead, HeadError> {
    let eol = match line_end(buf, 0) {
        Ok(Some(eol)) if eol >= limits.max_prologue => return refuse(414),
        Ok(Some(eol)) => eol,
        Ok(None) if buf.len() > limits.max_prologue => return refuse(414),
        Ok(None) => return Err(HeadError::Incomplete),
        Err(()) => return refuse(400),
    };
    let (method, raw_path, query) = prologue(&buf[..eol])?;
    let mut pos = eol + 2;
    let mut fields: Vec<(String, String)> = Vec::new();
    loop {
        let end = match line_end(buf, pos) {
            Ok(Some(end)) => end,
            Ok(None) if buf.len() - (eol + 2) > limits.max_headers => return refuse(400),
            Ok(None) => return Err(HeadError::Incomplete),
            Err(()) => return refuse(400),
        };
        if end + 2 - (eol + 2) > limits.max_headers {
            return refuse(400);
        }
        if end == pos {
            pos += 2;
            break;
        }
        fields.push(field(&buf[pos..end])?);
        pos = end + 2;
    }
    let mut headers = helidon_list(fields.iter().map(|(n, v)| (n.as_str(), v.as_str())));
    validate_host(&headers)?;
    let raw_path = absolute_form(raw_path, &mut headers)?;
    Ok(RequestHead {
        method,
        raw_path,
        query,
        headers,
        length: pos,
    })
}

/// One header line: a token name, a colon, and a value of visible characters, spaces, tabs and
/// obs-text, trimmed of spaces and tabs. A known name takes its canonical case.
fn field(line: &[u8]) -> Result<(String, String), HeadError> {
    let Some(colon) = line.iter().position(|&b| b == b':') else {
        return refuse(400);
    };
    let name = &line[..colon];
    if !is_token(name) {
        return refuse(400);
    }
    let mut value = &line[colon + 1..];
    while let [b' ' | b'\t', rest @ ..] = value {
        value = rest;
    }
    while let [rest @ .., b' ' | b'\t'] = value {
        value = rest;
    }
    if value.iter().any(|&c| (c < 0x20 && c != b'\t') || c == 0x7f) {
        return refuse(400);
    }
    let name = ascii(name);
    let name = match known_index(&name) {
        Some(i) => crate::headers::KNOWN[i].to_owned(),
        None => name,
    };
    Ok((name, latin1(value)))
}

/// The request line: method, path and query, or the status it is refused with.
fn prologue(line: &[u8]) -> Result<(String, String, String), HeadError> {
    let Some(first) = line.iter().position(|&b| b == b' ') else {
        return refuse(400);
    };
    let Some(second) = line[first + 1..].iter().position(|&b| b == b' ').map(|p| first + 1 + p) else {
        return refuse(400);
    };
    let method = &line[..first];
    let target = ascii(&line[first + 1..second]);
    if target.trim().is_empty() {
        return refuse(400);
    }
    match &line[second + 1..] {
        b"HTTP/1.1" => {}
        b"HTTP/1.0" => return refuse(505),
        _ => return refuse(400),
    }
    if !is_token(method) {
        return refuse(400);
    }
    let method = ascii(method);
    if method == "CONNECT" {
        connect_authority(&target)?;
        return Ok((method, target, String::new()));
    }
    let (before_fragment, fragment) = match target.find('#') {
        Some(i) => (&target[..i], Some(&target[i + 1..])),
        None => (target.as_str(), None),
    };
    let (path, query) = match before_fragment.find('?') {
        Some(i) => (&before_fragment[..i], Some(&before_fragment[i + 1..])),
        None => (before_fragment, None),
    };
    if fragment.is_some() {
        return refuse(400);
    }
    if path == "*" {
        if query.is_some() || method != "OPTIONS" {
            return refuse(400);
        }
    } else if is_absolute_form(path) {
        if !valid_authority_and_path(path) {
            return refuse(400);
        }
    } else if !path.starts_with('/') || !valid_path(path) {
        return refuse(400);
    }
    if let Some(query) = query
        && !valid_query(query)
    {
        return refuse(400);
    }
    Ok((method, path.to_owned(), query.unwrap_or_default().to_owned()))
}

fn is_unreserved(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~')
}

fn is_sub_delim(c: char) -> bool {
    matches!(c, '!' | '$' | '&' | '\'' | '(' | ')' | '*' | '+' | ',' | ';' | '=')
}

/// Escapes are `%` and two hex digits.
fn escapes_ok(text: &str) -> bool {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            if i + 2 >= b.len() || !b[i + 1].is_ascii_hexdigit() || !b[i + 2].is_ascii_hexdigit() {
                return false;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    true
}

/// A path as `java.net.URI` accepts it: RFC 2396 path characters, escapes, and non-ASCII
/// characters that are neither spaces nor controls.
fn valid_path(path: &str) -> bool {
    escapes_ok(path)
        && path.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(
                    c,
                    '-' | '_'
                        | '.'
                        | '!'
                        | '~'
                        | '*'
                        | '\''
                        | '('
                        | ')'
                        | ';'
                        | '/'
                        | ':'
                        | '@'
                        | '&'
                        | '='
                        | '+'
                        | '$'
                        | ','
                        | '%'
                )
                || (!c.is_ascii() && !c.is_whitespace() && !c.is_control())
        })
}

/// A query as Helidon's `UriValidator.validateQuery` accepts it (RFC 3986 `query`).
fn valid_query(query: &str) -> bool {
    escapes_ok(query)
        && query
            .chars()
            .all(|c| is_unreserved(c) || is_sub_delim(c) || matches!(c, ':' | '@' | '/' | '?' | '%'))
}

fn is_absolute_form(target: &str) -> bool {
    let Some(scheme_end) = target.find("://") else {
        return false;
    };
    let scheme = &target[..scheme_end];
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

fn scheme_of(target: &str) -> &str {
    &target[..target.find("://").unwrap_or(0)]
}

fn authority_of(target: &str) -> &str {
    let rest = &target[target.find("://").map_or(0, |i| i + 3)..];
    &rest[..rest.find('/').unwrap_or(rest.len())]
}

fn valid_authority_and_path(target: &str) -> bool {
    let authority = authority_of(target);
    let path = &target[target.find("://").map_or(0, |i| i + 3) + authority.len()..];
    (path.is_empty() || valid_path(path)) && valid_host_port(authority)
}

/// Helidon's `UriValidator.validateNonIpLiteral`: RFC 3986 `reg-name` characters.
fn valid_reg_name(host: &str) -> bool {
    host.chars().all(|c| is_unreserved(c) || is_sub_delim(c) || c == '%')
}

/// Helidon's `UriValidator.validateIpLiteral`: a bracketed IPv6 address or IPvFuture.
fn valid_ip_literal(literal: &str) -> bool {
    let Some(inner) = literal.strip_prefix('[').and_then(|l| l.strip_suffix(']')) else {
        return false;
    };
    if let Some(future) = inner.strip_prefix(['v', 'V']) {
        let Some((version, rest)) = future.split_once('.') else {
            return false;
        };
        return !version.is_empty()
            && version.chars().all(|c| c.is_ascii_hexdigit())
            && !rest.is_empty()
            && rest.chars().all(|c| is_unreserved(c) || is_sub_delim(c) || c == ':');
    }
    inner.parse::<std::net::Ipv6Addr>().is_ok()
}

/// A port as Helidon's `validateHostPort` takes it: empty, or digits that fit a Java int.
fn valid_port(port: &str) -> bool {
    port.is_empty() || (port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<i32>().is_ok())
}

/// A `Host` value as Helidon's `doValidateHostHeader` takes it.
fn valid_host_port(host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    let start = host.find('[');
    let end = host.rfind(']');
    if start == Some(0) && (end == Some(host.len() - 1) || end.is_none()) {
        return valid_ip_literal(host);
    }
    let Some(colon) = host.rfind(':') else {
        return valid_reg_name(host);
    };
    if !valid_port(&host[colon + 1..]) {
        return false;
    }
    let name = &host[..colon];
    if start == Some(0) && end == Some(name.len().wrapping_sub(1)) {
        return valid_ip_literal(name);
    }
    valid_reg_name(name)
}

fn validate_host(headers: &Headers) -> Result<(), HeadError> {
    let mut hosts = headers.all("Host");
    match (hosts.next(), hosts.next()) {
        (Some(host), None) if valid_host_port(host) => Ok(()),
        _ => refuse(400),
    }
}

/// An absolute-form target names the host: Helidon sets `Host` to its authority, and refuses
/// `https` on a plain connection and `http(s)` without an authority or with user info.
fn absolute_form(raw_path: String, headers: &mut Headers) -> Result<String, HeadError> {
    if !is_absolute_form(&raw_path) {
        return Ok(raw_path);
    }
    let scheme = scheme_of(&raw_path).to_ascii_lowercase();
    let authority = authority_of(&raw_path);
    let http = scheme == "http" || scheme == "https";
    if http && (authority.is_empty() || authority.contains('@')) {
        return refuse(400);
    }
    if !authority.is_empty() {
        headers.set("Host", authority);
    }
    if scheme == "https" {
        return refuse(400);
    }
    Ok(raw_path)
}

/// A CONNECT target as Helidon's `connectPrologue` checks it.
fn connect_authority(path: &str) -> Result<(), HeadError> {
    let port_separator = if path.starts_with('[') {
        let Some(close) = path.find(']') else {
            return refuse(400);
        };
        if !valid_ip_literal(&path[..=close]) || !path[close + 1..].starts_with(':') {
            return refuse(400);
        }
        close + 1
    } else {
        match path.rfind(':') {
            Some(i) if i > 0 && path.find(':') == Some(i) && valid_reg_name(&path[..i]) => i,
            _ => return refuse(400),
        }
    };
    let port = &path[port_separator + 1..];
    let mut value = 0u32;
    for c in port.bytes() {
        if !c.is_ascii_digit() {
            return refuse(400);
        }
        value = value * 10 + u32::from(c - b'0');
        if value > 65_535 {
            return refuse(400);
        }
    }
    if port.is_empty() || value == 0 {
        return refuse(400);
    }
    if path.starts_with("[v") || path.starts_with("[V") {
        return refuse(501);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: HeadLimits = HeadLimits {
        max_prologue: 4096,
        max_headers: 4096,
    };

    fn status(head: &str) -> u16 {
        match parse(head.as_bytes(), LIMITS) {
            Ok(_) => 0,
            Err(HeadError::Refuse(s)) => s,
            Err(HeadError::Incomplete) => 1,
        }
    }

    fn ok(head: &str) -> RequestHead {
        parse(head.as_bytes(), LIMITS).expect(head)
    }

    // Prologues a Java probe ran through Helidon 27.0.3's Http1Prologue
    #[test]
    fn prologues_as_helidon_reads_them() {
        let h = "\r\nHost: a\r\n\r\n";
        assert_eq!(status(&format!("GET /a?b=c HTTP/1.1{h}")), 0);
        assert_eq!(status(&format!("GET /a%2fb HTTP/1.1{h}")), 0);
        for bad in [
            "/a%zz",
            "/a%2",
            "/a%",
            "/a\\b",
            "/a[b]",
            "/a|b",
            "/a\"b",
            "/a<b",
            "/a{b}",
            "/a^b",
            "/a`b",
            "/a\tb",
            "/a\u{1}b",
            "/a\u{7f}b",
            "*",
            "a",
            "https://h.example/a",
            "/a#f",
        ] {
            assert_eq!(status(&format!("GET {bad} HTTP/1.1{h}")), 400, "{bad}");
        }
        for bad_query in ["x=%zz", "x=a|b", "x[]=1", "x=\"1\"", "x={1}", "x=\\", "x=%2", "x=^"] {
            assert_eq!(status(&format!("GET /a?{bad_query} HTTP/1.1{h}")), 400, "{bad_query}");
        }
        for good_query in ["x=%20+y&&z=", "x=?1/", "x=%C3%A9", "x=;:@!$'()*,~", ""] {
            assert_eq!(status(&format!("GET /a?{good_query} HTTP/1.1{h}")), 0, "{good_query}");
        }
        assert_eq!(status(&format!("GET  /a HTTP/1.1{h}")), 400);
        assert_eq!(status(&format!("GET /a HTTP/1.1 {h}")), 400);
        assert_eq!(status(&format!("G@T /a HTTP/1.1{h}")), 400);
        assert_eq!(status(&format!(" /a HTTP/1.1{h}")), 400);
        assert_eq!(status(&format!("GET /a http/1.1{h}")), 400);
        assert_eq!(status(&format!("GET /a HTTP/1.0{h}")), 505);
        assert_eq!(status(&format!("GET /a HTTP/1.2{h}")), 400);
        assert_eq!(status(&format!("OPTIONS * HTTP/1.1{h}")), 0);
        assert_eq!(status(&format!("CONNECT h.example:443 HTTP/1.1{h}")), 0);
        let get = ok(&format!("get /caf\u{e9} HTTP/1.1{h}"));
        assert_eq!(
            (get.method.as_str(), get.raw_path.as_str()),
            ("get", "/caf\u{FFFD}\u{FFFD}")
        );
        let absolute = ok("GET http://other.example/a?q HTTP/1.1\r\nHost: api.example\r\n\r\n");
        assert_eq!(absolute.raw_path, "http://other.example/a");
        assert_eq!(absolute.query, "q");
        assert_eq!(absolute.headers.first("Host"), Some("other.example"));
    }

    // Header blocks a Java probe ran through Helidon 27.0.3's Http1HeadersParser
    #[test]
    fn headers_as_helidon_reads_them() {
        let p = "GET / HTTP/1.1\r\nHost: a\r\n";
        let head = ok(&format!(
            "{p}X-A:\tb \t\r\ncontent-type: x\r\nX-L: caf\u{e9}\r\nX-E:\r\n\r\n"
        ));
        let pairs: Vec<_> = head.headers.iter().collect();
        assert_eq!(
            pairs,
            [
                ("Host", "a"),
                ("Content-Type", "x"),
                ("X-L", "caf\u{c3}\u{a9}"),
                ("X-A", "b"),
                ("X-E", "")
            ]
        );
        for bad in [
            "X-A: a\u{7f}b\r\n",
            "X-A: a\u{1}b\r\n",
            " X-A: b\r\n",
            "X(A): b\r\n",
            ": b\r\n",
            "X-A b\r\n",
            "X-A: a\nb\r\n",
            "X-A: a\rb\r\n",
            "X-A: a\n",
            "X-Spaced : v\r\n",
            "Host: b\r\n",
        ] {
            assert_eq!(status(&format!("{p}{bad}\r\n")), 400, "{bad:?}");
        }
        assert_eq!(status("GET / HTTP/1.1\r\n\r\n"), 400);
        assert_eq!(status("GET / HTTP/1.1\r\nHost:\r\n\r\n"), 400);
        assert_eq!(status("GET / HTTP/1.1\r\nHost: a b\r\n\r\n"), 400);
        assert_eq!(status("GET / HTTP/1.1\r\nHost: a:x\r\n\r\n"), 400);
        assert_eq!(status("GET / HTTP/1.1\r\nHost: [::1]:8080\r\n\r\n"), 0);
        assert_eq!(status("GET / HTTP/1.1\r\nHost: a%20b:99999\r\n\r\n"), 0);
        assert_eq!(status("GET / HTTP/1.1\r\nHost: a\r\n"), 1);
        assert_eq!(status("GET / HTTP/1.1\nHost: a\r\n\r\n"), 400);
    }

    #[test]
    fn long_lines_are_refused() {
        let long = "a".repeat(5000);
        assert_eq!(status(&format!("GET /{long} HTTP/1.1\r\nHost: a\r\n\r\n")), 414);
        assert_eq!(status(&format!("GET /{long}")), 414);
        assert_eq!(
            status(&format!("GET / HTTP/1.1\r\nHost: a\r\nX-Big: {long}\r\n\r\n")),
            400
        );
    }
}
