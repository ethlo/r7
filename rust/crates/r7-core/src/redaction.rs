//! What the journal writes in place of a value it may not keep: a keyed fingerprint, as the
//! Java gateway's `Fingerprint`, `RedactingQuery` and `QueryParameterNameSet` write it.
//!
//! The journal is the contract here, so this follows Java to the byte, decoding quirks
//! included: the same value must fingerprint the same whichever gateway journaled it.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;

use aws_lc_rs::hmac;
use r7_config::percent;

/// The fewest characters a fingerprint key may have.
pub const MIN_KEY_LENGTH: usize = 32;

/// Prefix of every fingerprint, so a reader can tell one from a kept value.
pub const PREFIX: &str = "fp:";

const BASE64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// HMAC-SHA-256 of a value under the server's key, its first 64 bits as unpadded base64url
/// after `fp:`.
pub struct Fingerprint {
    key: hmac::Key,
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never the key
        f.write_str("Fingerprint[keyed]")
    }
}

impl Fingerprint {
    /// The key's UTF-8 bytes key the HMAC, as Java's `key.getBytes(UTF_8)`. Its length is
    /// checked where the configuration is.
    pub fn new(key: &str) -> Fingerprint {
        Fingerprint {
            key: hmac::Key::new(hmac::HMAC_SHA256, key.as_bytes()),
        }
    }

    /// The fingerprint of a text value: of its UTF-8 bytes.
    pub fn of_text(&self, value: &str) -> String {
        self.of_bytes(value.as_bytes())
    }

    /// The fingerprint of a header value as it arrived: each byte is a character
    /// (ISO-8859-1), and the characters' UTF-8 is what is keyed, as Java reads header values.
    pub fn of_latin1(&self, value: &[u8]) -> String {
        if value.is_ascii() {
            return self.of_bytes(value);
        }
        self.of_text(&latin1(value))
    }

    fn of_bytes(&self, value: &[u8]) -> String {
        let tag = hmac::sign(&self.key, value);
        let digest = tag.as_ref();
        let bits = u64::from_be_bytes(digest[..8].try_into().expect("32-byte tag"));
        let mut out = String::with_capacity(PREFIX.len() + 11);
        out.push_str(PREFIX);
        // Eleven 6-bit groups, most significant first; the last carries the final four bits
        // shifted up, as unpadded base64url encodes eight bytes
        for shift in (4..=58).rev().step_by(6) {
            out.push(char::from(BASE64URL[((bits >> shift) & 0x3F) as usize]));
        }
        out.push(char::from(BASE64URL[((bits << 2) & 0x3F) as usize]));
        out
    }
}

/// Bytes as ISO-8859-1 characters.
pub fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

/// Query parameters whose values the journal keeps, matched against the decoded name.
#[derive(Debug, Clone, Default)]
pub struct QueryNames {
    names: HashSet<String>,
    ignore_case: bool,
}

impl QueryNames {
    pub fn new<I: IntoIterator<Item = String>>(names: I, ignore_case: bool) -> QueryNames {
        QueryNames {
            names: names.into_iter().collect(),
            ignore_case,
        }
    }

    pub fn contains(&self, decoded: &str) -> bool {
        if !self.ignore_case {
            return self.names.contains(decoded);
        }
        self.names.contains(decoded) || self.names.iter().any(|name| name.eq_ignore_ascii_case(decoded))
    }
}

/// The query with every value not on the safe list fingerprinted, the rest as written. A bare
/// name (`?token`, `?token=`) is fingerprinted too: only the safe list could say it is harmless.
pub fn redact_query(query: &[u8], safe: &QueryNames, fingerprint: &Fingerprint) -> Vec<u8> {
    let mut out = Vec::with_capacity(query.len() + 16);
    for (i, pair) in query.split(|&b| b == b'&').enumerate() {
        if i > 0 {
            out.push(b'&');
        }
        if pair.is_empty() {
            continue;
        }
        let eq = pair.iter().position(|&b| b == b'=');
        let name = &pair[..eq.unwrap_or(pair.len())];
        match eq {
            _ if safe.contains(&percent::decode_query(name)) => out.extend_from_slice(pair),
            None => out.extend_from_slice(fingerprint.of_text(&percent::decode_query(name)).as_bytes()),
            // A bare name too, or a Base64 value, which may end in `=`
            Some(at) if pair[at..].iter().all(|&b| b == b'=') => {
                if !name.is_empty() {
                    out.extend_from_slice(fingerprint.of_text(&percent::decode_query(name)).as_bytes());
                }
                out.extend_from_slice(&pair[at..]);
            }
            Some(at) => {
                out.extend_from_slice(name);
                out.push(b'=');
                out.extend_from_slice(fingerprint.of_text(&percent::decode_query(&pair[at + 1..])).as_bytes());
            }
        }
    }
    out
}

/// A request line with its query redacted, at every journal level: the query is part of the
/// start line. A line whose `?` is not before the last space has no query to redact.
pub fn redact_request_line<'a>(line: &'a [u8], safe: &QueryNames, fingerprint: &Fingerprint) -> Cow<'a, [u8]> {
    let question = line.iter().position(|&b| b == b'?');
    let last_space = line.iter().rposition(|&b| b == b' ');
    match (question, last_space) {
        (Some(q), Some(space)) if space > q => {
            let mut out = Vec::with_capacity(line.len() + 16);
            out.extend_from_slice(&line[..=q]);
            out.extend_from_slice(&redact_query(&line[q + 1..space], safe, fingerprint));
            out.extend_from_slice(&line[space..]);
            Cow::Owned(out)
        }
        _ => Cow::Borrowed(line),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_safe_name_matches_in_any_case_of_ascii() {
        let names = QueryNames::new(["page".to_owned()], true);
        assert!(names.contains("PAGE"));
        assert!(!QueryNames::new(["page".to_owned()], false).contains("Page"));
    }
}
