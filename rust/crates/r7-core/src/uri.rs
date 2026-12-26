//! A URI as Java's `java.net.URI` reads one (RFC 2396, with its own allowances): enough to tell
//! what it refuses outright, its scheme, and whether its authority names a host.

/// The parts of a URI that r7 looks at.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Uri {
    pub scheme: Option<String>,
    /// The host of a server-based authority; `None` for an opaque URI, a missing authority, or one
    /// Java reads as registry-based (`my_host:80`, where `_` cannot be in a host name).
    pub host: Option<String>,
    pub port: Option<u16>,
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

/// What Java refuses anywhere: a blank, a control character, a character outside its sets, or a
/// `%` without two hex digits.
fn check_characters(text: &str) -> Result<(), String> {
    let bytes = text.as_bytes();
    for (i, c) in text.char_indices() {
        let refused =
            c.is_control() || c.is_whitespace() || matches!(c, '"' | '<' | '>' | '\\' | '^' | '`' | '{' | '|' | '}');
        if refused {
            return Err(format!("Illegal character at index {i}"));
        }
        if c == '%' {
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
fn server(authority: &str) -> Result<Option<(String, Option<u16>)>, String> {
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if let Some(rest) = host_port.strip_prefix('[') {
        let Some((literal, after)) = rest.split_once(']') else {
            return Err("Expected closing bracket for IPv6 address".to_owned());
        };
        if literal.parse::<std::net::Ipv6Addr>().is_err() {
            return Err("Malformed IPv6 address".to_owned());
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

fn port_of(text: &str) -> Result<Option<u16>, String> {
    if text.is_empty() {
        return Ok(None);
    }
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Illegal character in port number".to_owned());
    }
    // Java keeps any run of digits as the port; past a u16 it is no real port, and the target's
    // connect fails, so it is kept as absent here
    Ok(text.parse().ok())
}

/// RFC 2396's hostname: labels of letters, digits and `-`, not starting or ending with `-`, the
/// last starting with a letter, an optional trailing dot.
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
    labels.iter().all(label_ok) && labels.last().is_some_and(|l| l.as_bytes()[0].is_ascii_alphabetic())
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
