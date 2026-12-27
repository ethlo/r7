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
        let xff: Vec<&str> = headers.all("X-Forwarded-For").collect();
        if !xff.is_empty() {
            let joined = xff.join(",");
            if !joined.trim().is_empty() {
                return self.resolve_chain(&joined).unwrap_or_else(|| socket(true));
            }
        }
        let mut real = headers.all("X-Real-IP");
        if let (Some(first), None) = (real.next(), real.next())
            && let Some(candidate) = parse_literal(first.trim()).filter(|_| !first.trim().is_empty())
        {
            return RemoteInfo {
                address: Some(candidate),
                source: IpSource::XRealIp,
                trusted_peer: true,
            };
        }
        socket(true)
    }

    fn resolve_chain(&self, xff: &str) -> Option<RemoteInfo> {
        let parsed: Vec<IpAddr> = xff.split(',').map(|p| parse_literal(p.trim())).collect::<Option<_>>()?;
        let address = parsed
            .iter()
            .rev()
            .find(|a| !self.is_trusted(Some(**a)))
            .or(parsed.first())
            .copied();
        Some(RemoteInfo {
            address,
            source: IpSource::XForwardedFor,
            trusted_peer: true,
        })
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
        let garbage = resolver().resolve(peer, &headers(&[("X-Forwarded-For", "not-an-address, 10.1.2.3")]));
        assert_eq!((garbage.address, garbage.source), (peer, IpSource::Socket));
        let real = resolver().resolve(peer, &headers(&[("X-Real-IP", " 203.0.113.9 ")]));
        assert_eq!(real.source, IpSource::XRealIp);
        let untrusted = resolver().resolve(
            Some("192.0.2.1".parse().unwrap()),
            &headers(&[("X-Real-IP", "203.0.113.9")]),
        );
        assert_eq!((untrusted.source, untrusted.trusted_peer), (IpSource::Socket, false));
    }
}
