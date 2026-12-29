//! An address range as `trusted_proxies` and the `RemoteAddr` predicate take it: an IPv4 or IPv6
//! address with an optional prefix length, parsed and refused as Java's `CidrRange` does.
//!
//! `compat/vectors/cidr-ranges.json` is the contract.

use std::fmt;
use std::net::IpAddr;

/// A parsed range, shown as it was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CidrRange {
    network: Vec<u8>,
    mask: Vec<u8>,
    source: String,
}

impl CidrRange {
    /// Reads `cidr`, or says what is wrong with it in Java's words.
    pub fn parse(cidr: &str) -> Result<Self, String> {
        if crate::validation::is_blank(cidr) {
            return Err("CIDR must not be null or blank".to_owned());
        }
        let invalid = |detail: &str| format!("Invalid IP or CIDR notation: '{cidr}'{detail}");
        let parts: Vec<&str> = cidr.split('/').collect();
        if parts.len() > 2 {
            return Err(invalid(""));
        }
        let host = parts[0];
        if host.contains(['[', ']', '%']) {
            // Java's InetAddress also reads [::1] and a zone such as fe80::1%eth0, which name an
            // address, not a network: refused
            return Err(invalid(
                " (write an IPv6 address without brackets or a zone, such as fe80::1)",
            ));
        }
        let ipv6 = host.contains(':');
        // An IPv6 address may end in an IPv4 address (2001:db8::10.0.0.1): it is held to the same form
        let ipv4_part = if ipv6 {
            &host[host.rfind(':').map_or(0, |i| i + 1)..]
        } else {
            host
        };
        if (!ipv6 || ipv4_part.contains('.'))
            && !ipv4_part.is_empty()
            && ipv4_part.bytes().all(|b| b == b'.' || b.is_ascii_digit())
            && !is_dotted_quad(ipv4_part)
        {
            // Java's InetAddress also reads 10.0.0 as 10.0.0.0 and 10.1 as 10.0.0.1, forms no
            // other tool agrees on: refused
            return Err(invalid(
                " (an IPv4 address is four numbers from 0 to 255, such as 10.0.0.0)",
            ));
        }
        let address = parse_literal(host).ok_or_else(|| invalid(""))?;
        if let IpAddr::V6(v6) = address
            && let Some(v4) = v6.to_ipv4_mapped()
        {
            return Err(invalid(&format!(
                " (an IPv4-mapped address; write the IPv4 address, {v4})"
            )));
        }
        let bytes: Vec<u8> = match address {
            IpAddr::V4(v4) => v4.octets().to_vec(),
            IpAddr::V6(v6) => v6.octets().to_vec(),
        };
        let max = bytes.len() * 8;
        let prefix = match parts.get(1) {
            Some(prefix) => {
                if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(invalid(" (prefix length must be a non-negative integer)"));
                }
                prefix.parse::<i32>().map_err(|_| invalid(""))? as usize
            }
            None => max,
        };
        if prefix > max {
            return Err(format!("Subnet mask must be between 0 and {max} for '{cidr}'"));
        }
        let mut mask = vec![0u8; bytes.len()];
        for i in 0..prefix {
            mask[i / 8] |= 1 << (7 - (i % 8));
        }
        let network = bytes.iter().zip(&mask).map(|(b, m)| b & m).collect();
        Ok(CidrRange {
            network,
            mask,
            source: cidr.to_owned(),
        })
    }

    /// Whether `address` is in the range. An IPv4-mapped IPv6 address is the IPv4 address it
    /// maps, as Java's `InetAddress` reads it.
    pub fn contains(&self, address: IpAddr) -> bool {
        let in_range = |bytes: &[u8]| {
            bytes.len() == self.network.len()
                && bytes
                    .iter()
                    .zip(&self.mask)
                    .zip(&self.network)
                    .all(|((b, m), n)| b & m == *n)
        };
        match address.to_canonical() {
            IpAddr::V4(v4) => in_range(&v4.octets()),
            IpAddr::V6(v6) => in_range(&v6.octets()),
        }
    }
}

impl fmt::Display for CidrRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.source)
    }
}

/// An address literal, never a host name. An IPv6 address may stand in brackets, as some proxies
/// write it in `X-Forwarded-For`.
pub fn parse_literal(text: &str) -> Option<IpAddr> {
    match text.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
        Some(ipv6) => ipv6.parse().ok().map(IpAddr::V6),
        None => text.parse().ok(),
    }
}

/// Whether `value` is four decimal numbers from 0 to 255 joined by dots, none with a leading
/// zero (which some resolvers read as octal).
pub fn is_dotted_quad(value: &str) -> bool {
    let octets: Vec<&str> = value.split('.').collect();
    octets.len() == 4
        && octets.iter().all(|octet| {
            !octet.is_empty()
                && octet.len() <= 3
                && octet.bytes().all(|b| b.is_ascii_digit())
                && !(octet.len() > 1 && octet.starts_with('0'))
                && octet.parse::<u16>().is_ok_and(|n| n <= 255)
        })
}
