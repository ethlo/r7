//! Bytes from the network and the journal as text.

use std::borrow::Cow;

/// `bytes` as UTF-8, or one character for each byte (ISO-8859-1, what HTTP once said a field value
/// is) when they are not.
pub fn read(bytes: &[u8]) -> Cow<'_, str> {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.into(),
        Err(_) => bytes.iter().map(|&b| char::from(b)).collect::<String>().into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_not_utf_8_is_a_character_for_each_byte() {
        assert_eq!(read(b"caf\xc3\xa9 \xe2\x82\xac"), "caf\u{e9} \u{20ac}");
        assert_eq!(read(b"caf\xe9"), "caf\u{e9}");
        assert_eq!(read(b"\xc3\xa9 \xe9"), "\u{c3}\u{a9} \u{e9}");
    }
}
