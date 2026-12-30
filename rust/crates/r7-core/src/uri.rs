//! The URLs in the configuration, and those r7 is redirected to: read as they are written, so that no
//! number, escape or case is turned into another before the checks see it.

/// The parts of a URL that r7 looks at.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Uri {
    /// `None` if there is no `://`
    pub scheme: Option<String>,
    /// `None` if there is no `://`, or no host after it that a server could have
    pub host: Option<String>,
    /// Whether a socket takes it is for the caller to say
    pub port: Option<u32>,
    pub path: String,
    pub query: Option<String>,
    pub fragment: Option<String>,
}

/// The URL, or why it is not one.
pub fn parse(text: &str) -> Result<Uri, String> {
    let refused = |c: char| !c.is_ascii_graphic() || "\"<>\\^`{|}".contains(c);
    if let Some(at) = text.find(refused) {
        return Err(format!("Illegal character at index {at}"));
    }
    let (before, fragment) = split(text, '#');
    let (before, query) = split(before, '?');
    let malformed = || Err("Malformed escape".to_owned());
    if !is_escaped(query.unwrap_or_default()) || !is_escaped(fragment.unwrap_or_default()) {
        return malformed();
    }
    let mut uri = Uri {
        query: query.map(str::to_owned),
        fragment: fragment.map(str::to_owned),
        ..Uri::default()
    };
    let Some((scheme, rest)) = before.split_once("://") else {
        before.clone_into(&mut uri.path);
        return if is_escaped(before) { Ok(uri) } else { malformed() };
    };
    uri.scheme = Some(scheme.to_owned());
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    // The `%` of an IPv6 zone begins no escape
    if !is_escaped(path) || !(is_escaped(authority) || authority.starts_with('[')) {
        return malformed();
    }
    path.clone_into(&mut uri.path);
    if let Some((host, port)) = host_and_port(authority) {
        uri.host = Some(host.to_owned());
        uri.port = port;
    }
    Ok(uri)
}

fn split(text: &str, at: char) -> (&str, Option<&str>) {
    text.split_once(at)
        .map_or((text, None), |(before, after)| (before, Some(after)))
}

/// Whether each `%` begins an escape.
fn is_escaped(text: &str) -> bool {
    text.split('%')
        .skip(1)
        .all(|after| matches!(after.as_bytes(), [a, b, ..] if a.is_ascii_hexdigit() && b.is_ascii_hexdigit()))
}

/// The host, and the port if any, of an authority without a user; `None` if it is not one.
fn host_and_port(authority: &str) -> Option<(&str, Option<u32>)> {
    // The colons of an IPv6 address are in its brackets
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.contains(']') => (host, port),
        _ => (authority, ""),
    };
    let port = match port {
        "" => None,
        port => Some(
            port.bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| port.parse().ok())
                .flatten()?,
        ),
    };
    let valid = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        // A zone is for `host_problem` to name, as are four numbers that are no address
        Some(address) => split(address, '%').0.parse::<std::net::Ipv6Addr>().is_ok(),
        None => is_host_name(host) || is_four_numbers(host),
    };
    valid.then_some((host, port))
}

fn is_four_numbers(host: &str) -> bool {
    let is_number = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    host.split('.').count() == 4 && host.split('.').all(is_number)
}

/// Labels of letters, digits, `-` and `_`, no `-` at either end of one, and a dot at the end if
/// any. The last of several does not start with a digit, or it could be read as an address.
/// `_` is in no host name of RFC 1123 but in many container and service names.
fn is_host_name(host: &str) -> bool {
    let labels: Vec<&str> = host.strip_suffix('.').unwrap_or(host).split('.').collect();
    let in_name = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    labels
        .iter()
        .all(|l| !l.is_empty() && l.bytes().all(in_name) && !l.starts_with('-') && !l.ends_with('-'))
        && (labels.len() == 1 || !labels[labels.len() - 1].starts_with(|c: char| c.is_ascii_digit()))
}

/// What is wrong with the host of a URL r7 connects to, or `None`. An
/// IPv6 zone names an interface on one machine; a name whose only label starts with a digit, such
/// as `123` or `0x7f`, is read by the system resolver as an IPv4 address; and numbers that are not
/// a strict dotted quad, such as `010.0.0.1`, are read differently by different resolvers.
pub fn host_problem(host: &str) -> Option<&'static str> {
    if let Some(address) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        if address.contains('%') {
            return Some("must not name an IPv6 zone (such as %eth0)");
        }
        return None;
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

/// Whether the URL's authority holds an `@`, read as text so a
/// URL that does not parse is covered too.
pub fn has_user_info(url: &str) -> bool {
    user_info_end(url).is_some()
}

/// The URL as a message shows it: everything before its last `@`, and its query or fragment, as
/// `******`. What is refused may not be the URL it was meant to be (`user:pw@host`, or a password
/// with a `/` in it), so an `@` anywhere counts as the end of user info. With a `?` or `#` before
/// that `@`, either side can be the secret, and only the scheme is shown, and that there is user info.
pub fn redacted(url: &str) -> std::borrow::Cow<'_, str> {
    const MASK: &str = "******";
    let (before, rest) = match url.rfind('@') {
        Some(at) => {
            let before = &url[..authority_start(url).unwrap_or(0)];
            if url[..at].contains(['?', '#']) {
                let host = if has_user_info(url) { "@******" } else { "" };
                return format!("{before}{MASK}{host}").into();
            }
            (before, &url[at..])
        }
        None => ("", url),
    };
    let end = rest.find(['?', '#']).map_or(rest.len(), |at| at + 1);
    if rest.len() == url.len() && end == rest.len() {
        return url.into();
    }
    let (user_info, query) = (
        if rest.len() < url.len() { MASK } else { "" },
        if end < rest.len() { MASK } else { "" },
    );
    format!("{before}{user_info}{}{query}", &rest[..end]).into()
}

/// `text` with the value of each parameter after its first `?`, and its fragment, as `******`: a
/// query can carry a key, and the names say enough of what it is. One with no value may be the key,
/// such as one in Base64 that ends in `=`. For a template, see `template::masked`.
pub fn with_masked_query(text: &str) -> std::borrow::Cow<'_, str> {
    const MASK: &str = "******";
    let (before, fragment) = split(text, '#');
    let (path, query) = split(before, '?');
    if query.is_none() && fragment.is_none() {
        return text.into();
    }
    let mut shown = path.to_owned();
    for (i, parameter) in query.iter().flat_map(|q| q.split('&')).enumerate() {
        shown.push(if i == 0 { '?' } else { '&' });
        match parameter.split_once('=') {
            Some((name, value)) if !value.trim_matches('=').is_empty() => {
                shown.push_str(name);
                shown.push('=');
                shown.push_str(MASK);
            }
            _ if parameter.is_empty() => {}
            _ => shown.push_str(MASK),
        }
    }
    if fragment.is_some() {
        shown.push('#');
        shown.push_str(MASK);
    }
    shown.into()
}

/// Where the authority starts: after a leading `//` (a scheme-relative URL), or after the
/// scheme's `://`, not one further in: what is before it must be able to be a scheme.
fn authority_start(url: &str) -> Option<usize> {
    if url.starts_with("//") {
        return Some(2);
    }
    let scheme = url.find("://")?;
    let in_scheme = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.');
    url[..scheme].bytes().all(in_scheme).then_some(scheme + 3)
}

/// The last `@` in the authority.
fn user_info_end(url: &str) -> Option<usize> {
    let start = authority_start(url)?;
    let end = url[start..].find(['/', '?', '#']).map_or(url.len(), |e| start + e);
    url[start..end].rfind('@').map(|at| start + at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_is_a_name_or_an_address() {
        let host = |text: &str| parse(text).unwrap().host;
        for name in [
            "api.example.com",
            "my_service",
            "_x.tenant_a.svc.",
            "xn--bcher-kva",
            "127.0.0.1",
            "[::1]",
            // For `host_problem` to refuse, with its reason
            "123",
            "0x7f",
            "010.0.0.1",
            "[fe80::1%eth0]",
            "[fe80::1%25eth0]",
        ] {
            assert_eq!(host(&format!("http://{name}:8080/x")).as_deref(), Some(name));
            assert_eq!(host(&format!("http://{name}")).as_deref(), Some(name));
        }
        for none in [
            "http://",
            "http:///x",
            "http://-a",
            "http://a..b",
            "http://a.0x7f",
            "http://1.2.3",
            "http://a:b",
            "http://a:99999999999",
            "http://u@a",
            "http://[::1",
            "http://[zz]",
            "http://[::192.168.001.1]",
            "http://a[1]",
            "localhost:8080",
            "mailto:a",
        ] {
            assert_eq!(host(none), None, "{none}");
        }
        for refused in [
            "http://a b",
            "http://å",
            "http://a/%zz",
            "http://a?%zz",
            "http://a#%zz",
            "http://a%zz",
            "a%zz",
            "http://a/p://[::1%zz]",
            "http://a?u=http://[::1%zz]",
            "http://a/{id}",
            "http://a/\u{1}",
        ] {
            assert!(parse(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_host_that_resolvers_may_read_as_a_number_is_a_problem() {
        for fine in ["my_service", "a.b.", "4.example.com", "10.0.0.1", "[::1]"] {
            assert_eq!(host_problem(fine), None, "{fine}");
        }
        for problem in ["123", "0x7f", "123.", "010.0.0.1", "1.2.3", "[fe80::1%eth0]"] {
            assert!(host_problem(problem).is_some(), "{problem}");
        }
    }

    #[test]
    fn the_parts_are_as_written() {
        let uri = parse("HTTPS://Host:070000/a%2Fb?c=[1]&d=/?#e").unwrap();
        assert_eq!(uri.scheme.as_deref(), Some("HTTPS"));
        assert_eq!((uri.host.as_deref(), uri.port), (Some("Host"), Some(70000)));
        assert_eq!(
            (uri.path.as_str(), uri.query.as_deref()),
            ("/a%2Fb", Some("c=[1]&d=/?"))
        );
        assert_eq!(uri.fragment.as_deref(), Some("e"));
    }

    #[test]
    fn a_masked_query_keeps_its_names() {
        assert_eq!(
            with_masked_query("/h?key=pw&b=c=d&&pw&e="),
            "/h?key=******&b=******&&******&******"
        );
        assert_eq!(
            with_masked_query("https://h/x?key=$12345&b={pw}"),
            "https://h/x?key=******&b=******"
        );
        assert_eq!(with_masked_query("https://h/x?pw#x=y"), "https://h/x?******#******");
        assert_eq!(with_masked_query("https://h/x#pw?a=b"), "https://h/x#******");
        assert_eq!(with_masked_query("https://h/x?cHc=="), "https://h/x?******");
        assert_eq!(with_masked_query("https://h/x"), "https://h/x");
    }

    #[test]
    fn neither_user_info_nor_a_query_is_shown() {
        for plain in ["http://backend:8080/x", "", "backend", "/x", "/x?"] {
            assert_eq!(redacted(plain), plain);
        }
        assert_eq!(redacted("http://backend/x?key=pw#y"), "http://backend/x?******");
        assert_eq!(redacted("/x#pw"), "/x#******");
        assert_eq!(redacted("http://user:pw@backend:8080"), "http://******@backend:8080");
        assert_eq!(redacted("http://user:pa ss@word@backend/x@y"), "http://******@y");
        assert_eq!(redacted("http://user:p/w@backend/x"), "http://******@backend/x");
        assert_eq!(redacted("http://user:p?w@backend/x"), "http://******");
        assert_eq!(redacted("https://backend/x?token=user@pw"), "https://******");
        assert_eq!(redacted("https://user:pw@backend/x#a@pw"), "https://******@******");
        assert_eq!(redacted("/x?token=user@pw"), "******");
        assert_eq!(redacted("user:pw@backend/x"), "******@backend/x");
        assert_eq!(redacted("https:/user:pw@backend/x"), "******@backend/x");
        assert_eq!(redacted("user:pw@https://backend"), "******@https://backend");
        assert_eq!(redacted("user:pw@https://a@backend"), "******@backend");
        assert_eq!(redacted("user:pw://a@backend"), "******@backend");
        assert_eq!(redacted("//svc:pw@backend/x"), "//******@backend/x");
        assert_eq!(
            redacted("//svc:pw@backend/x?next=https://example.org"),
            "//******@backend/x?******"
        );
        assert!(has_user_info("http://******@backend") && !has_user_info("http://backend/x@y"));
    }
}
