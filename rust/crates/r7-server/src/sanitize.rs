//! What never reaches an upstream: hop-by-hop headers, headers the client's `Connection` names,
//! forwarding claims, and `X-Forwarded-For`/`-Proto` unless a trusted proxy sent them (Java's
//! `UpstreamHeaderSanitizer`).

use crate::headers::Headers;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    HopByHop,
    Te,
    Upgrade,
    ProxyChain,
    Forwarding,
}

fn is_separator(c: u8) -> bool {
    c == b'-' || c == b'_'
}

/// `name` spelled as `lower_hyphenated`, any case, `-` or `_` where it has `-`.
fn is_name(name: &str, lower_hyphenated: &str) -> bool {
    name.len() == lower_hyphenated.len()
        && name.bytes().zip(lower_hyphenated.bytes()).all(|(c, expected)| {
            if expected == b'-' {
                is_separator(c)
            } else {
                c.to_ascii_lowercase() == expected
            }
        })
}

/// `X-Forwarded-*` in any case, with `-` or `_` for each separator.
fn is_forwarded_family(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() > 12
        && b[0].eq_ignore_ascii_case(&b'x')
        && is_separator(b[1])
        && b[2..11].eq_ignore_ascii_case(b"forwarded")
        && is_separator(b[11])
}

fn kind_of(name: &str) -> Option<Kind> {
    let eq = |other: &str| name.eq_ignore_ascii_case(other);
    if eq("TE") {
        Some(Kind::Te)
    } else if eq("Upgrade") {
        Some(Kind::Upgrade)
    } else if eq("Connection") || eq("Keep-Alive") || eq("Proxy-Connection") || eq("Proxy-Authorization") {
        Some(Kind::HopByHop)
    } else if eq("X-Forwarded-For") || eq("X-Forwarded-Proto") {
        Some(Kind::ProxyChain)
    } else if [
        "forwarded",
        "x-real-ip",
        "x-client-ip",
        "x-rewrite-url",
        "true-client-ip",
        "x-original-url",
        "x-cluster-client-ip",
    ]
    .iter()
    .any(|n| is_name(name, n))
        || is_forwarded_family(name)
    {
        Some(Kind::Forwarding)
    } else {
        None
    }
}

fn is_ows(c: char) -> bool {
    c == ' ' || c == '\t'
}

/// Whether the request asks for a WebSocket: `Upgrade: websocket`, listed in `Connection`
/// (RFC 9110 §7.8), and no body, which a tunnel has no place for. Any other `Upgrade` goes no
/// further than r7.
pub fn asks_for_web_socket(headers: &Headers) -> bool {
    headers
        .first("Upgrade")
        .is_some_and(|protocol| protocol.eq_ignore_ascii_case("websocket"))
        && headers.all("Connection").any(|line| {
            line.split(',')
                .any(|t| t.trim_matches(is_ows).eq_ignore_ascii_case("Upgrade"))
        })
        && !headers.contains("Transfer-Encoding")
        && headers
            .all("Content-Length")
            .all(|length| length.trim_matches(is_ows).bytes().all(|b| b == b'0'))
}

pub fn sanitize(headers: &mut Headers, trusted_peer: bool) {
    // One look to learn what the first Upgrade and every Connection say, then one pass that
    // drops every field the rules or a Connection token name: removing names one at a time
    // went over the whole list once per name
    let mut upgrade = false;
    let mut connection = false;
    let mut any = false;
    for name in headers.names() {
        let Some(kind) = kind_of(name) else {
            continue;
        };
        any = true;
        if kind == Kind::Upgrade {
            upgrade = true;
        } else if kind == Kind::HopByHop && name.eq_ignore_ascii_case("Connection") {
            connection = true;
        }
    }
    if !any {
        return;
    }
    let web_socket = upgrade && asks_for_web_socket(headers);
    let mut named: Vec<String> = Vec::new();
    if connection {
        for line in headers.all("Connection") {
            for token in line.split(',') {
                let token = token.trim_matches(is_ows);
                let protected = ["keep-alive", "close", "Host", "Content-Length", "Transfer-Encoding"]
                    .iter()
                    .any(|p| token.eq_ignore_ascii_case(p))
                    || (web_socket && token.eq_ignore_ascii_case("Upgrade"));
                if !token.is_empty() && !protected {
                    named.push(token.to_owned());
                }
            }
        }
    }
    headers.retain(|name| {
        if named.iter().any(|token| name.eq_ignore_ascii_case(token)) {
            return false;
        }
        match kind_of(name) {
            None => true,
            Some(Kind::HopByHop | Kind::Te | Kind::Forwarding) => false,
            Some(Kind::Upgrade) => web_socket,
            Some(Kind::ProxyChain) => trusted_peer,
        }
    });
    if web_socket {
        headers.set("Connection", "Upgrade");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_what_java_strips() {
        let mut h = Headers::new();
        for (n, v) in [
            ("Host", "a"),
            ("Connection", "keep-alive, X-Secret, Content-Length"),
            ("X-Secret", "s"),
            ("Keep-Alive", "timeout=5"),
            ("TE", "trailers"),
            ("Upgrade", "h2c"),
            ("X_Forwarded_User", "m"),
            ("X-Forwarded-For", "1.2.3.4"),
            ("Forwarded", "for=x"),
            ("X-Real_IP", "1.2.3.4"),
            ("Content-Length", "5"),
            ("X-Kept", "k"),
        ] {
            h.add(n, v);
        }
        sanitize(&mut h, false);
        assert_eq!(
            h.iter().collect::<Vec<_>>(),
            [("Host", "a"), ("Content-Length", "5"), ("X-Kept", "k")]
        );
    }

    #[test]
    fn keeps_a_websocket_upgrade() {
        let mut h = Headers::new();
        h.add("Connection", "Upgrade");
        h.add("Upgrade", "websocket");
        h.add("Connection", "close");
        sanitize(&mut h, true);
        assert_eq!(
            h.iter().collect::<Vec<_>>(),
            [("Upgrade", "websocket"), ("Connection", "Upgrade")]
        );
    }
}
