//! Who sent a request: the socket peer, or, behind a trusted proxy, the first untrusted address
//! in `X-Forwarded-For` (Java's `RemoteAddressResolver`).

use std::net::{IpAddr, SocketAddr};

use http::HeaderValue;
use r7_config::cidr::{CidrRange, parse_literal};

use crate::headers::Headers;

/// Where the remote address came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpSource {
    Socket,
    XForwardedFor,
    XRealIp,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteInfo {
    pub address: Option<IpAddr>,
    pub source: IpSource,
    /// Whether the socket peer is a trusted proxy.
    pub trusted_peer: bool,
}

#[derive(Debug, Clone, Default)]
pub struct RemoteAddressResolver {
    trusted: Vec<CidrRange>,
}

impl RemoteAddressResolver {
    pub fn new(trusted: Vec<CidrRange>) -> Self {
        Self { trusted }
    }

    fn is_trusted(&self, address: Option<IpAddr>) -> bool {
        address.is_some_and(|a| self.trusted.iter().any(|r| r.contains(a)))
    }

    /// Whose request it is, as the socket or a trusted proxy says. Where the proxy says something
    /// that is no address, nobody knows: the address is then `None`, never the proxy's own, which
    /// a rule for the proxy's network would match.
    pub fn resolve(&self, peer: Option<IpAddr>, headers: &Headers) -> RemoteInfo {
        let socket = |trusted_peer| match peer {
            Some(address) => RemoteInfo {
                address: Some(address),
                source: IpSource::Socket,
                trusted_peer,
            },
            None => RemoteInfo {
                address: None,
                source: IpSource::Unknown,
                trusted_peer,
            },
        };
        if !self.is_trusted(peer) {
            return socket(false);
        }
        let named = |address: Option<IpAddr>, source| RemoteInfo {
            address,
            source: if address.is_some() { source } else { IpSource::Unknown },
            trusted_peer: true,
        };
        let xff: Vec<&str> = headers.all("X-Forwarded-For").collect();
        // Several lines are one list (RFC 9110 5.3), and a list of nothing is no address
        let chain = xff.join(",");
        if !chain.trim().is_empty() {
            // X-Real-IP is not asked for what this chain does not say: a proxy that writes the one
            // may pass on the client's own other
            return named(self.resolve_chain(&chain), IpSource::XForwardedFor);
        }
        let real: Vec<&str> = headers.all("X-Real-IP").collect();
        match real.as_slice() {
            // Neither header, or an empty one: the proxy speaks for itself
            [] => socket(true),
            [one] if one.trim().is_empty() => socket(true),
            [one] => named(parse_literal(one.trim()), IpSource::XRealIp),
            // One of them may be the client's
            _ => named(None, IpSource::XRealIp),
        }
    }

    /// The entry of the first hop, from the right, that is not a trusted proxy. What is left of
    /// it is only what that hop claims, and is not read. The leftmost when all are trusted.
    fn resolve_chain(&self, xff: &str) -> Option<IpAddr> {
        let mut address = None;
        for entry in xff.rsplit(',') {
            address = parse_literal(entry.trim());
            if !self.is_trusted(address) {
                break;
            }
        }
        address
    }
}

/// An address as Java's `IpAddresses.format` writes it: dotted quad, or RFC 5952 IPv6.
pub fn format(address: IpAddr) -> String {
    address.to_canonical().to_string()
}

/// A connection's peer, and its address as `X-Forwarded-For` names it: written once for the
/// connection rather than once for each of its requests.
#[derive(Clone)]
pub struct Peer {
    pub address: SocketAddr,
    pub forwarded: HeaderValue,
}

impl Peer {
    pub fn new(address: SocketAddr) -> Peer {
        Peer {
            address,
            // Digits, dots and colons: always a field value
            forwarded: HeaderValue::try_from(format(address.ip())).unwrap_or(HeaderValue::from_static("unknown")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolver() -> RemoteAddressResolver {
        RemoteAddressResolver::new(vec![
            CidrRange::parse("127.0.0.1/32").unwrap(),
            CidrRange::parse("10.0.0.0/8").unwrap(),
        ])
    }

    fn headers(pairs: &[(&str, &str)]) -> Headers {
        let mut h = Headers::new();
        for (n, v) in pairs {
            h.add(*n, *v);
        }
        h
    }

    #[test]
    fn walks_the_chain_from_a_trusted_peer() {
        let peer = Some("127.0.0.1".parse().unwrap());
        let r = resolver().resolve(
            peer,
            &headers(&[("X-Forwarded-For", "198.51.100.1, 203.0.113.7, 10.1.2.3")]),
        );
        assert_eq!(r.address, Some("203.0.113.7".parse().unwrap()));
        assert_eq!(r.source, IpSource::XForwardedFor);
        let real = resolver().resolve(peer, &headers(&[("X-Real-IP", " 203.0.113.9 ")]));
        assert_eq!(real.source, IpSource::XRealIp);
        let untrusted = resolver().resolve(
            Some("192.0.2.1".parse().unwrap()),
            &headers(&[("X-Real-IP", "203.0.113.9")]),
        );
        assert_eq!((untrusted.source, untrusted.trusted_peer), (IpSource::Socket, false));
    }

    /// `compat/vectors/remote-addresses.json`
    #[test]
    fn the_vectors_hold() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../../compat/vectors/remote-addresses.json")).expect("vectors");
        let texts = |value: &serde_json::Value| -> Vec<String> {
            let texts = value.as_array().expect("texts").iter();
            texts.map(|text| text.as_str().expect("text").to_owned()).collect()
        };
        let trusted = texts(&vectors["trusted_proxies"]);
        let resolver = RemoteAddressResolver::new(
            trusted
                .iter()
                .map(|range| CidrRange::parse(range).expect("range"))
                .collect(),
        );
        for case in vectors["cases"].as_array().expect("cases") {
            let mut headers = Headers::new();
            for line in texts(&case["x_forwarded_for"]) {
                headers.add("X-Forwarded-For", line.as_str());
            }
            for line in texts(&case["x_real_ip"]) {
                headers.add("X-Real-IP", line.as_str());
            }
            let address = |value: &serde_json::Value| value.as_str().map(|a| a.parse::<IpAddr>().expect("address"));
            let found = resolver.resolve(address(&case["peer"]), &headers);
            let source = match found.source {
                IpSource::Socket => "SOCKET",
                IpSource::XForwardedFor => "X_FORWARDED_FOR",
                IpSource::XRealIp => "X_REAL_IP",
                IpSource::Unknown => "UNKNOWN",
            };
            assert_eq!(found.address, address(&case["address"]), "{case}");
            assert_eq!(case["source"], source, "{case}");
            assert_eq!(case["trusted_peer"], found.trusted_peer, "{case}");
        }
    }
}
