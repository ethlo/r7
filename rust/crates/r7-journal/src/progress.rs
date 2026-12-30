//! `.r7_checkpoints`: how far a tailer has read each segment, and where the exchanges it still
//! has open began. A tailer carries on from it, and the gateway decides by it when a segment may
//! go.
//!
//! ```json
//! {"version": 1, "shards": {"0": {
//!   "segments": {"1": {"state": "finished"}, "2": {"state": "reading", "offset": 4096, "next_sequence": 7}},
//!   "open": {"segment": 1, "offset": 1024, "sequence": 1, "request_ids": ["..."]}
//! }}}
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

pub const FILE_NAME: &str = ".r7_checkpoints";
const VERSION: u32 = 1;

/// How far one tailer has come.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkpoints {
    version: u32,
    pub shards: BTreeMap<i32, Shard>,
    /// Files told about for having a name that gives them no place in any shard.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub unplaced: BTreeSet<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Shard {
    /// By their sequence.
    pub segments: BTreeMap<i64, Progress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open: Option<Open>,
}

/// How far a segment has been read.
///
/// The states without fields have braces so that one with fields it should not have is refused: serde
/// takes any for a unit variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase", deny_unknown_fields)]
pub enum Progress {
    /// Up to an offset, and the sequence expected there.
    Reading { offset: u64, next_sequence: i64 },
    /// To its end and delivered in full: it may be deleted.
    Finished {},
    /// To its end, but something readable in it was not delivered: it must not be deleted.
    Undelivered {},
    /// Not readable by this tailer. Looked at again on every listing: a newer tailer, or the file
    /// replaced, may change that.
    Unreadable {},
}

/// The exchanges of a shard that have not ended, and the first entry of the oldest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Open {
    pub segment: i64,
    pub offset: u64,
    pub sequence: i64,
    pub request_ids: BTreeSet<String>,
}

impl Default for Checkpoints {
    fn default() -> Checkpoints {
        Checkpoints {
            version: VERSION,
            shards: BTreeMap::new(),
            unplaced: BTreeSet::new(),
        }
    }
}

impl Checkpoints {
    /// Of the tailer whose checkpoint directory this is.
    pub fn read(checkpoint_dir: &Path) -> io::Result<Checkpoints> {
        let bytes = std::fs::read(checkpoint_dir.join(FILE_NAME))?;
        Checkpoints::parse(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// An error for anything it cannot tell: a segment taken for finished is deleted, and one taken
    /// for unread is delivered again.
    pub fn parse(bytes: &[u8]) -> Result<Checkpoints, String> {
        let read: Checkpoints = if bytes.trim_ascii_start().starts_with(b"{") {
            serde_json::from_slice(bytes).map_err(|e| e.to_string())?
        } else {
            before_version_1(bytes)?
        };
        if read.version != VERSION {
            return Err(format!("version {} of the checkpoint file is not known", read.version));
        }
        for (shard, progress) in &read.shards {
            if progress.open.as_ref().is_some_and(|open| open.request_ids.is_empty()) {
                return Err(format!("does not name the open exchanges of shard {shard}"));
            }
        }
        Ok(read)
    }

    pub fn to_json(&self) -> Vec<u8> {
        let mut json = serde_json::to_vec_pretty(self).expect("only numbers and strings");
        json.push(b'\n');
        json
    }

    /// Whether the tailer has read the segment to its end, delivered everything in it, and does not
    /// need it to rebuild an exchange still open.
    pub fn is_done_with(&self, shard: i32, sequence: i64) -> bool {
        self.shards.get(&shard).is_some_and(|shard| {
            shard.segments.get(&sequence) == Some(&Progress::Finished {})
                && shard.open.as_ref().is_none_or(|open| open.segment > sequence)
        })
    }
}

/// The file as beta.5 and earlier wrote it, so that a tailer carries on after an upgrade:
///
/// ```text
/// journal-<shard>-<segment>=<offset>\:<next sequence>
/// open.<shard>=<segment>\:<offset>\:<sequence>
/// open.<shard>.<n>=<request id>
/// unparsed-<file name>=-3\:-1
/// ```
fn before_version_1(bytes: &[u8]) -> Result<Checkpoints, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    let mut read = Checkpoints::default();
    let mut ids: BTreeMap<i32, BTreeSet<String>> = BTreeMap::new();
    for line in text.lines().filter(|l| !l.trim().is_empty() && !l.starts_with('#')) {
        old_entry(line, &mut read, &mut ids).ok_or_else(|| format!("cannot be read: {line:?}"))?;
    }
    for (shard, request_ids) in ids {
        let open = read.shards.get_mut(&shard).and_then(|shard| shard.open.as_mut());
        open.ok_or_else(|| format!("does not say where the open exchanges of shard {shard} began"))?
            .request_ids = request_ids;
    }
    // A tailer with nothing to say removed its file, so this one was cut short
    if read == Checkpoints::default() {
        return Err("holds no checkpoint".to_owned());
    }
    Ok(read)
}

fn old_entry(line: &str, read: &mut Checkpoints, ids: &mut BTreeMap<i32, BTreeSet<String>>) -> Option<()> {
    // A name in the key can hold an escaped `=`
    let mut escaped = false;
    let end = line.find(|c| {
        let found = c == '=' && !escaped;
        escaped = c == '\\' && !escaped;
        found
    })?;
    let (key, value) = (unescaped(&line[..end])?, unescaped(&line[end + 1..])?);
    let numbers = || -> Option<Vec<i64>> { value.split(':').map(|n| n.parse().ok()).collect() };
    if let Some(segment) = key.strip_prefix("journal-") {
        let (shard, sequence) = segment.split_once('-')?;
        let progress = match numbers()?[..] {
            [-1, _] => Progress::Finished {},
            [-2, _] => Progress::Undelivered {},
            [-3, _] => Progress::Unreadable {},
            [offset, next_sequence] => Progress::Reading {
                offset: offset.try_into().ok()?,
                next_sequence,
            },
            _ => return None,
        };
        let shard = read.shards.entry(shard.parse().ok()?).or_default();
        shard.segments.insert(sequence.parse().ok()?, progress);
    } else if let Some(open) = key.strip_prefix("open.") {
        if let Some((shard, _)) = open.split_once('.') {
            ids.entry(shard.parse().ok()?).or_default().insert(value);
        } else {
            let [segment, offset, sequence] = numbers()?[..] else {
                return None;
            };
            read.shards.entry(open.parse().ok()?).or_default().open = Some(Open {
                segment,
                offset: offset.try_into().ok()?,
                sequence,
                request_ids: BTreeSet::new(),
            });
        }
    } else {
        read.unplaced.insert(key.strip_prefix("unparsed-")?.to_owned());
    }
    Some(())
}

fn unescaped(text: &str) -> Option<String> {
    let mut units: Vec<u16> = Vec::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        let c = match c {
            '\\' => match chars.next()? {
                't' => '\t',
                'n' => '\n',
                'f' => '\u{C}',
                'r' => '\r',
                'u' => {
                    // Half of a pair may stand in it
                    units.push(u16::from_str_radix(chars.as_str().get(..4)?, 16).ok()?);
                    chars = chars.as_str().get(4..)?.chars();
                    continue;
                }
                other => other,
            },
            c => c,
        };
        units.extend_from_slice(c.encode_utf16(&mut [0; 2]));
    }
    String::from_utf16(&units).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_written_reads_back() {
        let mut checkpoints = Checkpoints::default();
        let shard = checkpoints.shards.entry(0).or_default();
        shard.segments.extend([
            (1, Progress::Finished {}),
            (2, Progress::Undelivered {}),
            (3, Progress::Unreadable {}),
            (
                10,
                Progress::Reading {
                    offset: 4096,
                    next_sequence: 7,
                },
            ),
        ]);
        shard.open = Some(Open {
            segment: 2,
            offset: 1024,
            sequence: 1,
            request_ids: ["\"a\" \u{e6}\n".to_owned()].into(),
        });
        let json = checkpoints.to_json();
        assert_eq!(Checkpoints::parse(&json).expect("valid"), checkpoints);
        let json: serde_json::Value = serde_json::from_slice(&json).expect("JSON");
        assert_eq!(
            json,
            serde_json::json!({"version": 1, "shards": {"0": {
                "segments": {
                    "1": {"state": "finished"},
                    "2": {"state": "undelivered"},
                    "3": {"state": "unreadable"},
                    "10": {"state": "reading", "offset": 4096, "next_sequence": 7},
                },
                "open": {"segment": 2, "offset": 1024, "sequence": 1, "request_ids": ["\"a\" \u{e6}\n"]},
            }}})
        );
    }

    #[test]
    fn a_file_from_before_version_1_is_read() {
        let old = "#R7 Tailer Progress\n#Sun Dec 27 17:00:00 UTC 2026\njournal-0-1=-1\\:213\njournal-0-2=4096\\:7\n\
                   journal-1-4=-2\\:9\njournal-1-5=-3\\:-1\nunparsed-x\\=\\ y.r7f=-3\\:-1\nopen.0=1\\:1024\\:1\n\
                   open.0.0=a\\ b\\u00E6\\uD83D\\uDE00=\\\\\n";
        let new = br#"{"version": 1, "shards": {
            "0": {
                "segments": {"1": {"state": "finished"}, "2": {"state": "reading", "offset": 4096, "next_sequence": 7}},
                "open": {"segment": 1, "offset": 1024, "sequence": 1, "request_ids": ["a b\u00e6\ud83d\ude00=\\"]}
            },
            "1": {"segments": {"4": {"state": "undelivered"}, "5": {"state": "unreadable"}}}
        }, "unplaced": ["x= y.r7f"]}"#;
        assert_eq!(Checkpoints::parse(old.as_bytes()), Checkpoints::parse(new));
        assert!(Checkpoints::parse(new).is_ok());
    }

    #[test]
    fn a_file_that_cannot_be_read_in_full_is_refused() {
        for file in [
            "{",
            "{}",
            r#"{"version": 2, "shards": {}}"#,
            r#"{"version": 1, "shards": {"0": {"segments": {"1": {"state": "done"}}}}}"#,
            r#"{"version": 1, "shards": {"0": {"segments": {"1": {"state": "reading"}}}}}"#,
            r#"{"version": 1, "shards": {"0": {"segments": {"1": {"state": "finished", "more": 1}}}}}"#,
            r#"{"version": 1, "shards": {"0": {"segments": {"1": {"state": "undelivered", "more": 1}}}}}"#,
            r#"{"version": 1, "shards": {"0": {"segments": {"1": {"state": "unreadable", "more": 1}}}}}"#,
            r#"{"version": 1, "shards": {"0": {"segments": {}, "opne": {}}}}"#,
            r#"{"version": 1, "shards": {}, "more": 1}"#,
            r#"{"version": 1, "shards": {"0": {"segments": {}, "open": {"segment": 1, "offset": 1, "sequence": 1, "request_ids": []}}}}"#,
            r#"{"version": 1, "shards": {"0": {"segments": {"1": {"state": "reading", "offset": 1, "next_sequence": 1, "more": 1}}}}}"#,
            "",
            "#R7 Tailer Progress\n",
            "journal-0-1",
            "journal-0-1=x",
            "journal-0-1=-4:1",
            "journal-0-1=1024",
            "journal-0-1=-1",
            "journal-0-1=-1:garbage",
            "journal-0-1=-1:5:6",
            "journal-0-1\\=-1:5",
            "journal-x-1=-1:1",
            "open.0=?",
            "open.0.0=req-x",
            "open.0=1\\:1024\\:1",
            "open.0=1:1:1\nopen.0.0=\\u12",
            "something=else",
        ] {
            assert!(Checkpoints::parse(file.as_bytes()).is_err(), "{file}");
        }
    }

    #[test]
    fn a_tailer_is_done_with_what_it_finished_and_does_not_need_again() {
        let mut read = Checkpoints::default();
        read.shards.entry(1).or_default().segments = [(2, Progress::Finished {})].into();
        let shard = read.shards.entry(0).or_default();
        let reading = Progress::Reading {
            offset: 4096,
            next_sequence: 12,
        };
        shard.segments = [
            (1, Progress::Finished {}),
            (2, Progress::Finished {}),
            (3, reading),
            (5, Progress::Undelivered {}),
        ]
        .into();
        assert!(read.is_done_with(0, 1) && read.is_done_with(0, 2) && read.is_done_with(1, 2));
        assert!(!read.is_done_with(0, 3), "read in part");
        assert!(!read.is_done_with(0, 4), "never read");
        assert!(!read.is_done_with(0, 5), "held back");
        assert!(!read.is_done_with(2, 1), "another shard");

        read.shards.get_mut(&0).expect("there").open = Some(Open {
            segment: 2,
            offset: 2048,
            sequence: 7,
            request_ids: ["req-x".to_owned()].into(),
        });
        assert!(read.is_done_with(0, 1), "before the oldest open exchange");
        assert!(!read.is_done_with(0, 2), "where the oldest open exchange began");
        assert!(read.is_done_with(1, 2), "another shard");
    }
}
