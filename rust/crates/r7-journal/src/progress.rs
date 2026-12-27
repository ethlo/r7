//! `.r7_checkpoints`: how far a tailer has read each segment, and where the exchanges it still
//! has open began. The Java tailer's file, a `java.util.Properties` one, which a Rust tailer
//! carries on from and which the gateway decides by when a segment may go.
//!
//! ```text
//! journal-<shard>-<segment>=<offset>:<next sequence>
//! open.<shard>=<segment>:<offset>:<sequence>
//! open.<shard>.<n>=<request id>
//! ```

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

pub const FILE_NAME: &str = ".r7_checkpoints";
/// Begins the keys that say where open exchanges began.
pub const OPEN_PREFIX: &str = "open.";
/// The offset of a segment read to its end and delivered in full: it may be deleted.
pub const FINISHED: i64 = -1;

pub fn segment_key(shard: i32, sequence: i64) -> String {
    format!("journal-{shard}-{sequence}")
}

/// How far one tailer has come, for whoever deletes what it no longer needs.
#[derive(Debug)]
pub struct Progress {
    entries: BTreeMap<String, String>,
    /// By shard, the segment its oldest open exchange began in. `None` for what cannot be read.
    oldest_open: Vec<(Option<i32>, Option<i64>)>,
}

impl Progress {
    /// Of the tailer whose checkpoint directory this is.
    pub fn read(checkpoint_dir: &Path) -> io::Result<Progress> {
        let bytes = std::fs::read(checkpoint_dir.join(FILE_NAME))?;
        let entries = parse_properties(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok(Progress::of(entries))
    }

    fn of(entries: BTreeMap<String, String>) -> Progress {
        let open = entries
            .iter()
            .filter_map(|(key, value)| Some((key.strip_prefix(OPEN_PREFIX)?, value)));
        let oldest_open = open
            // `<shard>` says where its oldest open exchange began; `<shard>.<n>` names them
            .filter(|(shard, _)| !shard.contains('.'))
            .map(|(shard, value)| (shard.parse().ok(), first_number(value)))
            .collect();
        Progress { entries, oldest_open }
    }

    /// Whether the tailer has read the segment to its end, delivered everything in it, and does not
    /// need it to rebuild an exchange still open. Anything it cannot tell is a no.
    pub fn is_done_with(&self, shard: i32, sequence: i64) -> bool {
        let finished = self.entries.get(&segment_key(shard, sequence));
        let needed = |&(of, oldest): &(Option<i32>, Option<i64>)| {
            // Of a shard that cannot be read, it could be any segment of any
            of.is_none_or(|of| of == shard && oldest.is_none_or(|oldest| oldest <= sequence))
        };
        finished.and_then(|v| first_number(v)) == Some(FINISHED) && !self.oldest_open.iter().any(needed)
    }
}

/// The number before the first colon, with Java's idea of what may be around it (`String.trim`).
fn first_number(value: &str) -> Option<i64> {
    value.split(':').next()?.trim_matches(|c| c <= ' ').parse().ok()
}

/// The entries of a properties file; of a repeated key the last. An error for a `\u` escape
/// without four hex digits, as in Java.
pub fn parse_properties(bytes: &[u8]) -> Result<BTreeMap<String, String>, String> {
    let mut entries = BTreeMap::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let line;
        (line, rest) = logical_line(rest);
        if line.is_empty() {
            continue;
        }
        let mut key_end = 0;
        while key_end < line.len() && !is_blank(line[key_end]) && !matches!(line[key_end], b'=' | b':') {
            key_end += if line[key_end] == b'\\' { 2 } else { 1 };
        }
        let key_end = key_end.min(line.len());
        let mut value = trim_start(&line[key_end..]);
        if let [b'=' | b':', after @ ..] = value {
            value = trim_start(after);
        }
        entries.insert(unescape(&line[..key_end])?, unescape(value)?);
    }
    Ok(entries)
}

/// Written as `Properties.store` does, but in the order of the keys and without the date.
pub fn write_properties(comment: &str, entries: &BTreeMap<String, String>) -> Vec<u8> {
    let mut out = format!("#{comment}\n");
    for (key, value) in entries {
        escape(key, true, &mut out);
        out.push('=');
        escape(value, false, &mut out);
        out.push('\n');
    }
    // Everything outside printable ASCII is escaped
    out.into_bytes()
}

/// The next line with its continuations joined, without leading blanks; empty for a comment or a
/// blank line. And what follows it.
fn logical_line(bytes: &[u8]) -> (Vec<u8>, &[u8]) {
    let mut line = Vec::new();
    let mut rest = bytes;
    let mut first = true;
    loop {
        let end = rest
            .iter()
            .position(|b| matches!(b, b'\n' | b'\r'))
            .unwrap_or(rest.len());
        let natural = trim_start(&rest[..end]);
        rest = &rest[end..];
        rest = rest
            .strip_prefix(b"\r\n")
            .unwrap_or_else(|| rest.get(1..).unwrap_or_default());
        if first && matches!(natural.first(), Some(b'#' | b'!')) {
            return (Vec::new(), rest);
        }
        let backslashes = natural.iter().rev().take_while(|b| **b == b'\\').count();
        if backslashes % 2 == 0 {
            line.extend_from_slice(natural);
            return (line, rest);
        }
        line.extend_from_slice(&natural[..natural.len() - 1]);
        if rest.is_empty() {
            return (line, rest);
        }
        first = false;
    }
}

fn is_blank(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | 0x0C)
}

fn trim_start(bytes: &[u8]) -> &[u8] {
    let blanks = bytes.iter().take_while(|b| is_blank(**b)).count();
    &bytes[blanks..]
}

fn unescape(text: &[u8]) -> Result<String, String> {
    // UTF-16 units, as Java's: a pair of `\u` escapes is one character
    let mut units: Vec<u16> = Vec::with_capacity(text.len());
    let mut bytes = text.iter().copied();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            units.push(u16::from(byte));
            continue;
        }
        units.push(match bytes.next() {
            None => break,
            Some(b't') => 0x09,
            Some(b'n') => 0x0A,
            Some(b'f') => 0x0C,
            Some(b'r') => 0x0D,
            Some(b'u') => {
                let mut unit = 0;
                for _ in 0..4 {
                    let digit = bytes.next().and_then(|d| char::from(d).to_digit(16));
                    unit = unit << 4 | digit.ok_or("malformed \\uxxxx escape")? as u16;
                }
                unit
            }
            Some(other) => u16::from(other),
        });
    }
    Ok(String::from_utf16_lossy(&units))
}

fn escape(text: &str, key: bool, out: &mut String) {
    use std::fmt::Write;
    for (index, c) in text.chars().enumerate() {
        match c {
            ' ' if key || index == 0 => out.push_str("\\ "),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\u{C}' => out.push_str("\\f"),
            '\\' | '=' | ':' | '#' | '!' => {
                out.push('\\');
                out.push(c);
            }
            ' '..='~' => out.push(c),
            _ => {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    let _ = write!(out, "\\u{unit:04X}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_the_java_tailer_stored_is_read() {
        // As java.util.Properties stores it
        let stored =
            b"#R7 Tailer Progress\n#Sun Dec 27 17:00:00 UTC 2026\njournal-0-1=-1\\:213\njournal-0-2=4096\\:7\nopen.0=1\\:1024\\:1\nopen.0.0=a\\ b\\u00E6\n";
        let read = parse_properties(stored).expect("valid");
        assert_eq!(read["journal-0-1"], "-1:213");
        assert_eq!(read["journal-0-2"], "4096:7");
        assert_eq!(read["open.0"], "1:1024:1");
        assert_eq!(read["open.0.0"], "a b\u{e6}");
        assert_eq!(read.len(), 4);
    }

    #[test]
    fn a_tailer_is_done_with_what_it_finished_and_does_not_need_again() {
        let done = |stored: &str, shard, sequence| {
            let entries = parse_properties(stored.as_bytes()).expect("valid");
            Progress::of(entries).is_done_with(shard, sequence)
        };
        let read = "journal-0-1=-1:5\njournal-0-2=-1:9\njournal-0-3=4096:12\njournal-1-2=-1:4\n";
        assert!(done(read, 0, 1) && done(read, 0, 2) && done(read, 1, 2));
        assert!(!done(read, 0, 3), "read in part");
        assert!(!done(read, 0, 4), "never read");
        assert!(!done("journal-0-1=-2:5\njournal-0-2=x", 0, 1), "held back");
        assert!(!done("journal-0-1=-2:5\njournal-0-2=x", 0, 2), "unreadable");
        assert!(done("journal-0-1 = \\t-1 :5", 0, 1) && !done("journal-0-1=\\u2003-1:5", 0, 1));

        let open = format!("{read}open.0=2\\:2048\\:7\nopen.0.0=req-x\n");
        assert!(done(&open, 0, 1), "before the oldest open exchange");
        assert!(!done(&open, 0, 2), "where the oldest open exchange began");
        assert!(done(&open, 1, 2), "another shard");

        let unreadable = format!("{read}open.0=?\n");
        assert!(!done(&unreadable, 0, 1) && done(&unreadable, 1, 2));
        assert!(!done(&format!("{read}open.x=3:1:1\n"), 1, 2), "of no known shard");
    }

    #[test]
    fn the_syntax_of_a_properties_file() {
        let text = b"  a : 1\r\n! note\nb=2\\\n   3\n\nc\nd = \\\\\ne\\=f==\n#x\\\ng=h";
        let read = parse_properties(text).expect("valid");
        let pairs: Vec<(&str, &str)> = read.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(
            pairs,
            [
                ("a", "1"),
                ("b", "23"),
                ("c", ""),
                ("d", "\\"),
                ("e=f", "="),
                ("g", "h")
            ]
        );
        assert!(parse_properties(b"a=\\u12").is_err());
    }

    #[test]
    fn what_is_written_reads_back() {
        let entries: BTreeMap<String, String> = [
            ("journal-0-1", "-1:213"),
            ("open.0.0", " id: #1\t=\\\u{e6}\u{1F600}\n"),
            ("k k", "v v"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into();
        let written = write_properties("R7 Tailer Progress", &entries);
        assert!(written.is_ascii());
        assert_eq!(parse_properties(&written).expect("valid"), entries);
        assert!(String::from_utf8_lossy(&written).starts_with("#R7 Tailer Progress\njournal-0-1=-1\\:213\n"));
    }
}
