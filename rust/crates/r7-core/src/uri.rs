//! A URI as Java's `java.net.URI` reads one (RFC 2396, with its own allowances): enough to tell
//! what it refuses outright, its scheme, and whether its authority names a host.

/// The parts of a URI that r7 looks at.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Uri {
    pub scheme: Option<String>,
    /// The host of a server-based authority; `None` for an opaque URI, a missing authority, or one
    /// Java reads as registry-based (`my_host:80`, where `_` cannot be in a host name).
    pub host: Option<String>,
    /// As Java keeps it: any number up to `i32::MAX`; whether a socket takes it is the connect's
    /// business.
    pub port: Option<u32>,
    pub path: String,
    pub query: Option<String>,
    pub fragment: Option<String>,
}

/// Java's `URI.create`: the URI, or why it is refused.
pub fn parse(text: &str) -> Result<Uri, String> {
    check_characters(text)?;
    let mut uri = Uri::default();
    let mut rest = text;
    if let Some(colon) = scheme_end(text) {
        let scheme = &text[..colon];
        if scheme.is_empty() {
            return Err("Expected scheme name".to_owned());
        }
        let mut chars = scheme.chars();
        let first_alpha = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
        if !first_alpha || !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
            return Err("Illegal character in scheme name".to_owned());
        }
        uri.scheme = Some(scheme.to_owned());
        rest = &text[colon + 1..];
        if rest.is_empty() {
            return Err("Expected scheme-specific part".to_owned());
        }
        if !rest.starts_with('/') {
            // Opaque, such as mailto:x: no authority, so no host
            return Ok(uri);
        }
    }
    let before_fragment = match rest.split_once('#') {
        Some((before, fragment)) => {
            if fragment.contains('#') {
                return Err("Illegal character in fragment".to_owned());
            }
            uri.fragment = Some(fragment.to_owned());
            before
        }
        None => rest,
    };
    let (hierarchical, query) = match before_fragment.split_once('?') {
        Some((h, q)) => (h, Some(q.to_owned())),
        None => (before_fragment, None),
    };
    uri.query = query;
    // Brackets are reserved for an IPv6 host: Java allows them in a query or fragment, not a path
    let path_of = |path: &str| {
        if path.contains(['[', ']']) {
            Err("Illegal character in path".to_owned())
        } else {
            Ok(path.to_owned())
        }
    };
    if let Some(after) = hierarchical.strip_prefix("//") {
        let end = after.find('/').unwrap_or(after.len());
        let authority = &after[..end];
        uri.path = path_of(&after[end..])?;
        if authority.is_empty() {
            if uri.path.is_empty() && uri.query.is_none() {
                return Err("Expected authority".to_owned());
            }
            return Ok(uri);
        }
        if let Some((host, port)) = server(authority)? {
            uri.host = Some(host);
            uri.port = port;
        }
    } else {
        uri.path = path_of(hierarchical)?;
    }
    Ok(uri)
}

/// Where the scheme ends: a `:` before any `/`, `?` or `#`.
fn scheme_end(text: &str) -> Option<usize> {
    let colon = text.find(':')?;
    let stop = text.find(['/', '?', '#']).unwrap_or(text.len());
    (colon < stop).then_some(colon)
}

/// Where a bracketed IPv6 host sits in the authority, whose `%` starts a zone, not an escape.
fn ipv6_span(text: &str) -> Option<std::ops::Range<usize>> {
    let start = scheme_end(text).map_or(0, |colon| colon + 1) + 2;
    let after = text.get(start - 2..)?.strip_prefix("//")?;
    let authority = &after[..after.find(['/', '?', '#']).unwrap_or(after.len())];
    let open = authority.find('[')?;
    let close = authority[open..].find(']').map_or(authority.len(), |c| open + c);
    Some(start + open..start + close)
}

/// What Java refuses anywhere: a blank, a control character, a character outside its sets, or a
/// `%` without two hex digits (but a zone's, in an IPv6 host).
fn check_characters(text: &str) -> Result<(), String> {
    let bytes = text.as_bytes();
    let ipv6 = ipv6_span(text);
    for (i, c) in text.char_indices() {
        let refused =
            c.is_control() || c.is_whitespace() || matches!(c, '"' | '<' | '>' | '\\' | '^' | '`' | '{' | '|' | '}');
        if refused {
            return Err(format!("Illegal character at index {i}"));
        }
        if c == '%' && !ipv6.as_ref().is_some_and(|span| span.contains(&i)) {
            let hex = |j: usize| bytes.get(j).is_some_and(u8::is_ascii_hexdigit);
            if !hex(i + 1) || !hex(i + 2) {
                return Err(format!("Malformed escape pair at index {i}"));
            }
        }
    }
    Ok(())
}

/// A server-based authority's host and port, or `None` where Java falls back to a registry-based
/// one. A bracketed IPv6 literal that does not parse, or a port that is not a number, is refused.
fn server(authority: &str) -> Result<Option<(String, Option<u32>)>, String> {
    // User info ends at the first `@`; a second leaves no server-based authority
    let (user_info, host_port) = authority.split_once('@').map_or(("", authority), |(u, h)| (u, h));
    if user_info.contains(['[', ']']) {
        return Err("Illegal character in user info".to_owned());
    }
    if host_port.contains('@') {
        return if host_port.contains('[') {
            Err("Illegal character in hostname".to_owned())
        } else {
            Ok(None)
        };
    }
    if let Some(rest) = host_port.strip_prefix('[') {
        let Some((literal, after)) = rest.split_once(']') else {
            return Err("Expected closing bracket for IPv6 address".to_owned());
        };
        // A zone (scope id) after `%`: ASCII letters, digits, `_` and `.`
        let (address, zone) = literal.split_once('%').map_or((literal, None), |(a, z)| (a, Some(z)));
        if !is_ipv6(address) {
            return Err("Malformed IPv6 address".to_owned());
        }
        match zone {
            Some("") => return Err("scope id expected".to_owned()),
            Some(zone)
                if !zone
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.') =>
            {
                return Err("Illegal character in scope id".to_owned());
            }
            _ => {}
        }
        let port = match after {
            "" => None,
            _ => match after.strip_prefix(':') {
                Some(port) => port_of(port)?,
                None => return Ok(None),
            },
        };
        return Ok(Some((format!("[{literal}]"), port)));
    }
    let (host, port) = match host_port.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (host_port, None),
    };
    if !is_host_name(host) && !is_ipv4(host) {
        return Ok(None);
    }
    let port = match port {
        None => None,
        Some(port) => match port_of(port) {
            Ok(port) => port,
            Err(_) => return Ok(None),
        },
    };
    Ok(Some((host.to_owned(), port)))
}

/// Whether `address` is an IPv6 address as Java's `URI` reads one: its IPv4 part, if any, may
/// write a number with leading zeros (`192.168.001.1`), which `UrlHosts.problem` then refuses.
fn is_ipv6(address: &str) -> bool {
    let Some((head, tail)) = address.rsplit_once(':').filter(|(_, tail)| tail.contains('.')) else {
        return address.parse::<std::net::Ipv6Addr>().is_ok();
    };
    let numbers: Vec<Option<u8>> = tail
        .split('.')
        .map(|n| {
            (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                .then(|| n.parse::<u8>().ok())
                .flatten()
        })
        .collect();
    if numbers.len() != 4 || numbers.iter().any(Option::is_none) {
        return false;
    }
    let quad: Vec<String> = numbers.into_iter().flatten().map(|n| n.to_string()).collect();
    format!("{head}:{}", quad.join("."))
        .parse::<std::net::Ipv6Addr>()
        .is_ok()
}

/// Java's `UrlHosts.problem`: what is wrong with a host for a URL r7 connects to, or `None`. An
/// IPv6 zone names an interface on one machine; a name whose only label starts with a digit, such
/// as `123` or `0x7f`, is read by the system resolver as an IPv4 address; and numbers that are not
/// a strict dotted quad, such as `010.0.0.1`, are read differently by different resolvers.
pub fn host_problem(host: &str) -> Option<&'static str> {
    if let Some(address) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        if address.contains('%') {
            return Some("must not name an IPv6 zone (such as %eth0)");
        }
        let tail = address.rsplit_once(':').map_or(address, |(_, tail)| tail);
        return (tail.contains('.') && !r7_config::cidr::is_dotted_quad(tail)).then_some(
            "must write the IPv4 part of an IPv6 address as four numbers from 0 to 255, without leading zeros",
        );
    }
    // A trailing dot is the DNS root, not a second label
    let name = host.strip_suffix('.').unwrap_or(host);
    let numbers = !name.is_empty()
        && name
            .split('.')
            .all(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()));
    let bare_number = !name.contains('.') && name.starts_with(|c: char| c.is_ascii_digit());
    (!r7_config::cidr::is_dotted_quad(name) && (numbers || bare_number)).then_some(
        "must have a host that is a name starting with a letter, or an IPv4 address written as four numbers from 0 to 255",
    )
}

/// Java's `UrlHosts.hasUserInfo`: whether the URL's authority holds an `@`, read as text so a
/// URL that does not parse is covered too.
pub fn has_user_info(url: &str) -> bool {
    user_info_end(url).is_some()
}

/// Java's `UrlHosts.redacted`: the URL with any user info in its authority shown as `******`.
/// The last `@` before the path ends it, so no part of a password containing `@` shows.
pub fn redacted(url: &str) -> std::borrow::Cow<'_, str> {
    match (authority_start(url), user_info_end(url)) {
        (Some(start), Some(at)) => format!("{}******{}", &url[..start], &url[at..]).into(),
        _ => url.into(),
    }
}

/// Where the authority starts: after a leading `//` (a scheme-relative URL), or after the
/// scheme's `://`, not one in the path, query or fragment.
fn authority_start(url: &str) -> Option<usize> {
    if url.starts_with("//") {
        return Some(2);
    }
    let scheme = url.find("://")?;
    (!url[..scheme].contains(['/', '?', '#'])).then_some(scheme + 3)
}

/// The last `@` in the authority.
fn user_info_end(url: &str) -> Option<usize> {
    let start = authority_start(url)?;
    let end = url[start..].find(['/', '?', '#']).map_or(url.len(), |e| start + e);
    url[start..end].rfind('@').map(|at| start + at)
}

/// Java's `[0-9]{1,3}(\.[0-9]{1,3}){3}`: four runs of one to three digits, any value.
fn port_of(text: &str) -> Result<Option<u32>, String> {
    if text.is_empty() {
        return Ok(None);
    }
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Illegal character in port number".to_owned());
    }
    // Java keeps any run of digits up to an int's range as the port
    match text.parse::<i32>() {
        Ok(port) => Ok(Some(port.unsigned_abs())),
        Err(_) => Err("Malformed port number".to_owned()),
    }
}

/// RFC 2396's hostname: labels of letters, digits and `-`, not starting or ending with `-`, the
/// last starting with a letter when there are several, an optional trailing dot.
fn is_host_name(host: &str) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host);
    if host.is_empty() {
        return false;
    }
    let labels: Vec<&str> = host.split('.').collect();
    let label_ok = |l: &&str| {
        !l.is_empty()
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !l.starts_with('-')
            && !l.ends_with('-')
    };
    labels.iter().all(label_ok)
        && (labels.len() == 1 || labels.last().is_some_and(|l| l.as_bytes()[0].is_ascii_alphabetic()))
}

fn is_ipv4(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() == 4
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.len() <= 3
                && p.bytes().all(|b| b.is_ascii_digit())
                && p.parse::<u16>().is_ok_and(|v| v <= 255)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_as_java_reads_them() {
        let host = |text: &str| parse(text).unwrap().host;
        assert_eq!(
            host("http://api.example.com:8080/x"),
            Some("api.example.com".to_owned())
        );
        assert_eq!(host("http://127.0.0.1:9"), Some("127.0.0.1".to_owned()));
        assert_eq!(host("http://[::1]:9"), Some("[::1]".to_owned()));
        assert_eq!(host("http://my_host:80"), None);
        assert_eq!(host("localhost:8080"), None);
        assert!(parse("http://a b").is_err());
        assert!(parse("http://").is_err());
        assert!(parse("://x").is_err());
        // A single label may start with a digit; a last one of several may not
        assert_eq!(host("http://123:8080"), Some("123".to_owned()));
        assert_eq!(host("http://0x7f"), Some("0x7f".to_owned()));
        assert_eq!(host("http://a.0x7f"), None);
        assert_eq!(host("http://1.2.3:80"), None);
        // User info ends at the first `@`
        assert_eq!(host("http://first@second@example.org"), None);
        assert_eq!(host("http://a%40b@host:1/"), Some("host".to_owned()));
        assert!(parse("http://a@b@[::1]").is_err());
    }

    #[test]
    fn user_info_is_never_shown() {
        assert_eq!(redacted("http://user:pw@backend:8080"), "http://******@backend:8080");
        assert_eq!(
            redacted("http://user:pa ss@word@backend/x@y"),
            "http://******@backend/x@y"
        );
        assert_eq!(redacted("http://backend/x@y"), "http://backend/x@y");
        assert_eq!(redacted("backend@x"), "backend@x");
        assert_eq!(redacted("//svc:pw@backend/x"), "//******@backend/x");
        assert_eq!(
            redacted("//svc:pw@backend/x?next=https://example.org"),
            "//******@backend/x?next=https://example.org"
        );
        assert!(has_user_info("http://******@backend") && !has_user_info("http://backend/x@y"));
    }

    #[test]
    fn ports_and_user_info_as_java_reads_them() {
        let parsed = parse("http://h:70000").unwrap();
        assert_eq!((parsed.host.as_deref(), parsed.port), (Some("h"), Some(70000)));
        assert_eq!(parse("http://h:2147483647").unwrap().port, Some(2_147_483_647));
        assert_eq!(parse("http://h:2147483648").unwrap().host, None);
        assert!(parse("http://[::1]:2147483648").is_err());
        assert!(parse("https://user[old]@backend/").is_err());
        assert_eq!(
            parse("https://user%5Bold%5D@backend/").unwrap().host.as_deref(),
            Some("backend")
        );
    }

    #[test]
    fn zones_as_java_reads_them() {
        let host = |text: &str| parse(text).unwrap().host;
        assert_eq!(host("http://[fe80::1%25eth0]:80"), Some("[fe80::1%25eth0]".to_owned()));
        assert_eq!(host("http://[fe80::1%eth0]"), Some("[fe80::1%eth0]".to_owned()));
        assert_eq!(host("http://[fe80::1%e.x]"), Some("[fe80::1%e.x]".to_owned()));
        for refused in [
            "http://[fe80::1%]",
            "http://[fe80::1%e%20]",
            "http://[fe80::1%e-1]",
            "http://[fe80::1%e:1]",
            "http://[zz%1]",
            "http://a/?q=%zz",
            "http://a/[%zz]",
        ] {
            assert!(parse(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn brackets_and_hashes_where_java_takes_them() {
        for refused in ["http://a.example.com/items[1]", "http://a/x#a#b", "x[1]"] {
            assert!(parse(refused).is_err(), "{refused}");
        }
        for taken in [
            "http://a/x?q=[1]",
            "http://a/x#f[1]",
            "http://[::1]:9/p",
            "http://a/x?q=#",
            "mailto:a[1]",
        ] {
            assert!(parse(taken).is_ok(), "{taken}");
        }
    }
}
