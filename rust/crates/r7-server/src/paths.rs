//! Request paths: the origin form of a target, its decoding, and the guard against paths an
//! upstream could read differently (Java's `RequestPaths` and `RequestPathGuard`).

/// The target in origin form: an absolute-form target loses its scheme and authority.
pub fn origin_form(target: &str) -> &str {
    if target.is_empty() || target.starts_with('/') {
        return target;
    }
    match target.find("://") {
        Some(scheme) if scheme > 0 => match target[scheme + 3..].find('/') {
            Some(path) => &target[scheme + 3 + path..],
            None => "/",
        },
        _ => target,
    }
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// Appends `bytes` decoded as UTF-8, each malformed byte re-escaped as upper-case `%XX`.
fn flush(bytes: &mut Vec<u8>, out: &mut String) {
    let mut rest = bytes.as_slice();
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(text) => {
                out.push_str(text);
                break;
            }
            Err(e) => {
                let (valid, after) = rest.split_at(e.valid_up_to());
                out.push_str(std::str::from_utf8(valid).unwrap_or_default());
                // Java's decoder reports the malformed length; Rust's error_len matches it for
                // UTF-8, and a truncated sequence at the end is malformed as a whole
                let bad = e.error_len().unwrap_or(after.len());
                for &b in &after[..bad] {
                    out.push('%');
                    out.push(HEX[(b >> 4) as usize] as char);
                    out.push(HEX[(b & 0xf) as usize] as char);
                }
                rest = &after[bad..];
            }
        }
    }
    bytes.clear();
}

/// The path with its escapes decoded as UTF-8, except `%2F`, which stays as written; bytes that
/// are not UTF-8 come back escaped (`RequestPaths.decode`).
pub fn decode(raw: &str) -> String {
    if !raw.contains('%') {
        return raw.to_owned();
    }
    let b = raw.as_bytes();
    let len = b.len();
    let mut out = String::with_capacity(len);
    let mut bytes = Vec::new();
    let mut i = 0;
    while i < len {
        let escaped = if b[i] == b'%' && i + 2 < len {
            hex(b[i + 1]).zip(hex(b[i + 2]))
        } else {
            None
        };
        match escaped {
            Some((high, low)) => {
                let byte = high << 4 | low;
                if byte == b'/' {
                    flush(&mut bytes, &mut out);
                    out.push_str(&raw[i..i + 3]);
                } else {
                    bytes.push(byte);
                }
                i += 3;
            }
            None => {
                flush(&mut bytes, &mut out);
                let c = raw[i..].chars().next().unwrap_or_default();
                out.push(c);
                i += c.len_utf8();
            }
        }
    }
    flush(&mut bytes, &mut out);
    out
}

/// Why a decoded path is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Violation {
    DotSegment,
    EmptySegment,
    Backslash,
    ControlCharacter,
    ResidualEncoding,
    InvalidUtf8,
}

/// Whether `units[from..to]` is `.` or `..`.
fn is_dot_name<C: Copy + Into<char>>(units: &[C], from: usize, to: usize) -> bool {
    let segment = &units[from..to];
    !segment.is_empty() && segment.len() <= 2 && segment.iter().all(|&c| c.into() == '.')
}

fn is_high_byte(high: char, low: char) -> bool {
    matches!(high, '8'..='9' | 'a'..='f' | 'A'..='F') && low.is_ascii_hexdigit()
}

fn is_encoded_separator(high: char, low: char) -> bool {
    match high {
        '2' => matches!(low, '5' | 'e' | 'E' | 'f' | 'F'),
        '5' => matches!(low, 'c' | 'C'),
        _ => false,
    }
}

/// The first reason the decoded path is ambiguous, if any (`RequestPathGuard.check`).
pub fn check(decoded: &str) -> Option<Violation> {
    // A path is nearly always ASCII, where a byte is a character: no list of characters needed
    if decoded.is_ascii() {
        check_units(decoded.as_bytes())
    } else {
        check_units(&decoded.chars().collect::<Vec<char>>())
    }
}

fn check_units<C: Copy + Into<char>>(units: &[C]) -> Option<Violation> {
    let at = |i: usize| -> char { units[i].into() };
    let len = units.len();
    let mut segment_start = 0;
    let mut name_end: Option<usize> = None;
    for i in 0..=len {
        let c = if i < len { at(i) } else { '/' };
        if c == '/' {
            let end = name_end.unwrap_or(i);
            if is_dot_name(units, segment_start, end) {
                return Some(Violation::DotSegment);
            }
            // Many servers read `/a//b` as `/a/b`, and Tomcat `/a/;x/b` too, where r7 matches the
            // path as it came. The first `/` and a trailing one leave no segment empty
            if i > 0 && i < len && end == segment_start {
                return Some(Violation::EmptySegment);
            }
            segment_start = i + 1;
            name_end = None;
        } else if c == ';' {
            name_end.get_or_insert(i);
        } else if (c as u32) < 0x20 || c == '\u{7f}' {
            return Some(Violation::ControlCharacter);
        } else if c == '\\' {
            return Some(Violation::Backslash);
        } else if c == '%' && i + 2 < len && is_encoded_separator(at(i + 1), at(i + 2)) {
            return Some(Violation::ResidualEncoding);
        } else if c == '%' && i + 2 < len && is_high_byte(at(i + 1), at(i + 2)) {
            return Some(Violation::InvalidUtf8);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_form_drops_scheme_and_authority() {
        assert_eq!(origin_form("http://h.example/a?b"), "/a?b");
        assert_eq!(origin_form("http://h.example"), "/");
        assert_eq!(origin_form("/x"), "/x");
        assert_eq!(origin_form("h.example:443"), "h.example:443");
    }

    #[test]
    fn decode_keeps_encoded_slashes_and_escapes_bad_bytes() {
        assert_eq!(decode("/caf%C3%A9"), "/café");
        assert_eq!(decode("/a%2Fb%2fc"), "/a%2Fb%2fc");
        assert_eq!(decode("/a%FF"), "/a%FF");
        assert_eq!(decode("/a%ff%41"), "/a%FFA");
        assert_eq!(decode("/a%252e"), "/a%2e");
        assert_eq!(decode("/a%2"), "/a%2");
        assert_eq!(decode("/a%E2%82"), "/a%E2%82");
    }

    #[test]
    fn guard_refuses_ambiguous_paths() {
        assert_eq!(check("/a/../b"), Some(Violation::DotSegment));
        assert_eq!(check("/a/.;x/b"), Some(Violation::DotSegment));
        assert_eq!(check("/a/..."), None);
        assert_eq!(check("/a\\b"), Some(Violation::Backslash));
        assert_eq!(check("/a\u{0}b"), Some(Violation::ControlCharacter));
        assert_eq!(check("/a%2e%2e"), Some(Violation::ResidualEncoding));
        assert_eq!(check("/a%FF"), Some(Violation::InvalidUtf8));
        assert_eq!(check("/a%2F"), Some(Violation::ResidualEncoding));
        assert_eq!(check("/a%2"), None);
        assert_eq!(check("/a/%2Fb"), Some(Violation::ResidualEncoding));
    }

    #[test]
    fn guard_refuses_an_empty_segment() {
        for path in ["//", "//a", "///a", "/a//b", "/a//", "/é//b", "/;x/a", "/a/;x=1/b"] {
            assert_eq!(check(path), Some(Violation::EmptySegment), "{path}");
        }
        for path in ["", "/", "*", "/a/", "/a/b/", "/a;x/b", "/a/;jsessionid=1", "/é/"] {
            assert_eq!(check(path), None, "{path}");
        }
        assert_eq!(check("//../a"), Some(Violation::EmptySegment));
    }

    /// `compat/vectors/request-paths.json`
    #[test]
    fn the_vectors_hold() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../../compat/vectors/request-paths.json")).expect("vectors");
        for case in vectors["cases"].as_array().expect("cases") {
            let raw = case["raw"].as_str().expect("raw");
            let decoded = decode(raw);
            assert_eq!(decoded, case["decoded"], "{raw}");
            let violation = check(&decoded).map(|v| match v {
                Violation::DotSegment => "DOT_SEGMENT",
                Violation::EmptySegment => "EMPTY_SEGMENT",
                Violation::Backslash => "BACKSLASH",
                Violation::ControlCharacter => "CONTROL_CHARACTER",
                Violation::ResidualEncoding => "RESIDUAL_ENCODING",
                Violation::InvalidUtf8 => "INVALID_UTF8",
            });
            assert_eq!(violation, case["violation"].as_str(), "{raw}");
            assert_eq!(crate::filters::encode_path(&decoded), case["encoded"], "{raw}");
        }
        for case in vectors["query_values"].as_array().expect("query values") {
            let decoded = case["decoded"].as_str().expect("decoded");
            assert_eq!(
                crate::filters::encode_query_value(decoded),
                case["encoded"],
                "{decoded}"
            );
        }
    }
}
