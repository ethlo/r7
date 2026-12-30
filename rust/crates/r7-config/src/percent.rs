//! Percent-escapes (RFC 3986 §2.1), decoded.

/// `text` with each `%` and two hex digits as the byte they name, or `None` if a `%` has not two
/// after it.
pub fn decode(text: &[u8]) -> Option<Vec<u8>> {
    decoded(text, false)
}

/// A name or a value of a query, where `+` is a space. Escapes that are not UTF-8 are read as U+FFFD.
/// One with a broken escape is itself.
pub fn decode_query(text: &[u8]) -> String {
    let decoded = decoded(text, true);
    String::from_utf8_lossy(decoded.as_deref().unwrap_or(text)).into_owned()
}

fn decoded(text: &[u8], plus_is_space: bool) -> Option<Vec<u8>> {
    let digit = |at: usize| text.get(at).and_then(|&b| char::from(b).to_digit(16));
    let mut out = Vec::with_capacity(text.len());
    let mut at = 0;
    while let Some(&b) = text.get(at) {
        match b {
            b'%' => {
                out.push((digit(at + 1)? * 16 + digit(at + 2)?) as u8);
                at += 2;
            }
            b'+' if plus_is_space => out.push(b' '),
            b => out.push(b),
        }
        at += 1;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_are_decoded_or_refused_together() {
        assert_eq!(decode(b"a+%C3%A6%2b").as_deref(), Some("a+æ+".as_bytes()));
        for broken in ["%", "a%2", "%4", "%+1", "%-1", "%zz", "%41%", "%%41"] {
            assert_eq!(decode(broken.as_bytes()), None, "{broken}");
            assert_eq!(decode_query(broken.as_bytes()), broken);
        }
    }

    #[test]
    fn a_query_reads_a_plus_as_a_space() {
        assert_eq!(decode_query(b"a+b%20c%2B"), "a b c+");
        assert_eq!(decode_query(b"x%FF"), "x\u{FFFD}");
    }
}
