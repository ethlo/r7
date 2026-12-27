//! Reading fragments back (FORMAT.md §6): what recovery scans with, and what the tailer will.
//!
//! A position is only ever reached from the end of the preamble, a checkpoint, or a block
//! boundary, through Lengths whose CRCs were verified, so payload is never read as framing
//! (§6.1).

use crate::format::{
    self, BATCH_HEADER_SIZE, CODEC_ZSTD_BATCH, ENTRY_HEADER_SIZE, FIRST, FRAGMENT_HEADER_SIZE, FRAGMENT_MAGIC, FULL,
    LAST, MIDDLE, MIN_FRAGMENT_SIZE, be_u32,
};

/// One journal entry: the Sequence, the FlatBuffer `JournalEvent` and the raw payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub sequence: u32,
    pub fb: Vec<u8>,
    pub raw: Vec<u8>,
}

/// A committed record: one entry, or with Codec 2 a batch of them, all at `start`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub start: u64,
    pub end: u64,
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Read {
    Record(Record),
    /// Not enough bytes left for a fragment before the limit.
    End,
    /// A zero where a magic belongs, at `at`: nothing was written there.
    Unwritten {
        at: u64,
    },
    /// A fragment that does not parse, at `at`.
    Damaged {
        at: u64,
        problem: String,
    },
}

/// Fragments of one segment's bytes, up to `limit` (Data End, or the file's length).
pub struct Fragments<'a> {
    file: &'a [u8],
    limit: u64,
    block: u64,
    codec: u16,
}

impl<'a> Fragments<'a> {
    pub fn new(file: &'a [u8], limit: u64, block: u64, codec: u16) -> Fragments<'a> {
        assert!(format::is_valid_block_size(block), "invalid block size {block}");
        Fragments {
            file,
            limit: limit.min(file.len() as u64),
            block,
            codec,
        }
    }

    pub fn read(&self, position: u64) -> Read {
        let start = format::entry_start(position, self.block);
        if start + MIN_FRAGMENT_SIZE > self.limit {
            return Read::End;
        }
        let magic = self.u32_at(start);
        if magic == 0 {
            return Read::Unwritten { at: start };
        }
        let damaged = |problem: String| Read::Damaged { at: start, problem };
        if magic != FRAGMENT_MAGIC {
            return damaged(format!("bad fragment magic 0x{magic:08X}"));
        }
        let (kind, first_length) = match self.check(start) {
            Ok(fragment) => fragment,
            Err(problem) => return damaged(problem),
        };
        let (content, end) = match kind {
            FULL => {
                let from = (start + FRAGMENT_HEADER_SIZE) as usize;
                (
                    self.file[from..from + first_length as usize].to_vec(),
                    start + FRAGMENT_HEADER_SIZE + first_length,
                )
            }
            FIRST => match self.assemble(start, first_length) {
                Ok(assembled) => assembled,
                Err(problem) => return damaged(problem),
            },
            _ => return damaged("continuation fragment where an entry should start".into()),
        };
        let entries = if self.codec == CODEC_ZSTD_BATCH {
            inflate_batch(&content, self.file.len())
        } else {
            parse_entry(&content).map(|entry| vec![entry])
        };
        match entries {
            Ok(entries) => Read::Record(Record { start, end, entries }),
            Err(problem) => damaged(problem),
        }
    }

    /// Where reading resumes after damage at `damaged_at` in a sealed segment: the first FULL
    /// or FIRST at a block boundary, past a LAST whose start was lost, or the limit.
    pub fn resync(&self, damaged_at: u64) -> u64 {
        let mut boundary = format::next_boundary(damaged_at, self.block);
        while boundary + MIN_FRAGMENT_SIZE <= self.limit {
            if self.u32_at(boundary) == FRAGMENT_MAGIC
                && let Ok((kind, length)) = self.check(boundary)
            {
                match kind {
                    FULL | FIRST => return boundary,
                    LAST => return boundary + FRAGMENT_HEADER_SIZE + length,
                    _ => {}
                }
            }
            boundary += self.block;
        }
        self.limit
    }

    fn u32_at(&self, at: u64) -> u32 {
        be_u32(self.file, at as usize)
    }

    /// The type and Length of a fragment whose magic is in place, or why it does not parse.
    fn check(&self, at: u64) -> Result<(u8, u64), String> {
        let header = &self.file[at as usize..(at + FRAGMENT_HEADER_SIZE) as usize];
        let kind = header[4];
        if !(FULL..=LAST).contains(&kind) {
            return Err(format!("unknown fragment type {kind}"));
        }
        if header[5] != 0 {
            return Err(format!("unknown fragment flags {}", header[5] as i8));
        }
        let length = u64::from(be_u32(header, 8));
        let data = at + FRAGMENT_HEADER_SIZE;
        if length < 1 || data + length > format::next_boundary(at, self.block) {
            return Err(format!("fragment length {length} does not fit its block"));
        }
        if data + length > self.limit {
            return Err("fragment runs past the end of the data".into());
        }
        let crc = format::fragment_crc(header, &self.file[data as usize..(data + length) as usize]);
        if crc != be_u32(header, 12) {
            return Err("checksum mismatch".into());
        }
        Ok((kind, length))
    }

    /// A split entry's content and end, checked against §4.3's shape.
    fn assemble(&self, start: u64, first_length: u64) -> Result<(Vec<u8>, u64), String> {
        let mut position = format::next_boundary(start, self.block);
        if start + FRAGMENT_HEADER_SIZE + first_length != position {
            return Err("first fragment does not fill its block".into());
        }
        let from = (start + FRAGMENT_HEADER_SIZE) as usize;
        let mut content = self.file[from..from + first_length as usize].to_vec();
        loop {
            if position + MIN_FRAGMENT_SIZE > self.limit {
                return Err("split entry runs past the end of the data".into());
            }
            if self.u32_at(position) != FRAGMENT_MAGIC {
                return Err(format!("split entry is missing its continuation at offset {position}"));
            }
            let (kind, length) = self
                .check(position)
                .map_err(|problem| format!("continuation at offset {position}: {problem}"))?;
            let data = (position + FRAGMENT_HEADER_SIZE) as usize;
            content.extend_from_slice(&self.file[data..data + length as usize]);
            match kind {
                LAST => return Ok((content, position + FRAGMENT_HEADER_SIZE + length)),
                MIDDLE if length == format::continuation_capacity(self.block) => position += self.block,
                MIDDLE => return Err(format!("middle fragment at offset {position} does not fill its block")),
                other => {
                    return Err(format!(
                        "split entry interrupted by a fragment of type {other} at offset {position}"
                    ));
                }
            }
        }
    }
}

fn parse_entry(content: &[u8]) -> Result<Entry, String> {
    if content.len() < ENTRY_HEADER_SIZE {
        return Err(format!("entry too short to hold its header ({} bytes)", content.len()));
    }
    let fb_len = be_u32(content, 4) as i32;
    let raw_len = be_u32(content, 8) as i32;
    if fb_len < 0 || raw_len < 0 || ENTRY_HEADER_SIZE as u64 + fb_len as u64 + raw_len as u64 != content.len() as u64 {
        return Err(format!(
            "inconsistent entry lengths (content={}, fbLen={fb_len}, rawLen={raw_len})",
            content.len()
        ));
    }
    let fb_end = ENTRY_HEADER_SIZE + fb_len as usize;
    Ok(Entry {
        sequence: be_u32(content, 0),
        fb: content[ENTRY_HEADER_SIZE..fb_end].to_vec(),
        raw: content[fb_end..].to_vec(),
    })
}

/// The entries of a Codec 2 batch (§4.4). `ceiling` bounds the declared plain length, as the
/// file's size does in Java's reader, so a damaged header cannot ask for gigabytes.
fn inflate_batch(content: &[u8], ceiling: usize) -> Result<Vec<Entry>, String> {
    if content.len() < BATCH_HEADER_SIZE + 1 {
        return Err(format!("batch too short to hold its header ({} bytes)", content.len()));
    }
    let plain_length = be_u32(content, 0) as i32;
    let count = be_u32(content, 4) as i32;
    if count < 1
        || i64::from(plain_length) < i64::from(count) * ENTRY_HEADER_SIZE as i64
        || plain_length as usize > ceiling
    {
        return Err(format!(
            "inconsistent batch header (plainLength={plain_length}, entryCount={count})"
        ));
    }
    let plain = match zstd::bulk::decompress(&content[BATCH_HEADER_SIZE..], plain_length as usize) {
        Ok(plain) if plain.len() == plain_length as usize => plain,
        _ => return Err("cannot decompress batch".into()),
    };
    let mut entries = Vec::with_capacity(count as usize);
    let mut at = 0usize;
    for i in 0..count {
        if plain.len() - at < ENTRY_HEADER_SIZE {
            return Err(format!("batch entry {i} runs past the batch"));
        }
        let fb_len = be_u32(&plain, at + 4) as i32;
        let raw_len = be_u32(&plain, at + 8) as i32;
        let end = at as u64 + ENTRY_HEADER_SIZE as u64 + fb_len as u64 + raw_len as u64;
        if fb_len < 0 || raw_len < 0 || end > plain.len() as u64 {
            return Err(format!(
                "inconsistent lengths in batch entry {i} (fbLen={fb_len}, rawLen={raw_len})"
            ));
        }
        let entry = parse_entry(&plain[at..end as usize]).expect("lengths checked");
        if let Some(previous) = entries.last().map(|e: &Entry| e.sequence)
            && entry.sequence != previous.wrapping_add(1)
        {
            return Err(format!(
                "batch entry {i} has Sequence {} after {previous}",
                entry.sequence as i32
            ));
        }
        entries.push(entry);
        at = end as usize;
    }
    if at != plain.len() {
        return Err(format!("batch holds {} bytes after its last entry", plain.len() - at));
    }
    Ok(entries)
}

/// What reading a whole segment found besides its entries (FORMAT.md §6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Integrity {
    EntriesMissing {
        offset: u64,
        expected: u32,
        found: u32,
    },
    CorruptRegion {
        offset: u64,
        bytes_skipped: u64,
        reason: String,
    },
    SequenceRegression {
        offset: u64,
        expected: u32,
        found: u32,
    },
}

/// Every entry of a segment read as final (sealed, or being recovered), with what was lost.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Scan {
    pub records: Vec<Record>,
    pub integrity: Vec<Integrity>,
    /// One past the last valid record.
    pub data_end: u64,
    pub last_sequence: u32,
    pub stopped_on_regression: bool,
}

impl Scan {
    pub fn entry_count(&self) -> u64 {
        self.records.iter().map(|r| r.entries.len() as u64).sum()
    }

    pub fn missing(&self) -> u64 {
        self.integrity
            .iter()
            .map(|i| match i {
                Integrity::EntriesMissing { expected, found, .. } => u64::from(found - expected),
                _ => 0,
            })
            .sum()
    }
}

/// Reads `fragments` from the end of the preamble to its limit, resynchronising after damage
/// and tracking Sequences: recovery's scan. Damage is reported only once a valid record
/// follows it, since what lies past the last record of an unsealed segment is the ordinary
/// tail of a stop.
pub fn scan(fragments: &Fragments<'_>) -> Scan {
    let mut scan = Scan {
        data_end: format::PREAMBLE_SIZE,
        ..Scan::default()
    };
    let mut position = format::PREAMBLE_SIZE;
    let mut expected = format::FIRST_SEQUENCE;
    let mut damage: Option<(u64, String)> = None;
    while position < fragments.limit {
        let record = match fragments.read(position) {
            Read::End => break,
            Read::Record(record) => record,
            Read::Unwritten { at } => {
                damage.get_or_insert((at, "unwritten region".into()));
                position = fragments.resync(at);
                continue;
            }
            Read::Damaged { at, problem } => {
                damage.get_or_insert((at, problem));
                position = fragments.resync(at);
                continue;
            }
        };
        if let Some((offset, reason)) = damage.take() {
            scan.integrity.push(Integrity::CorruptRegion {
                offset,
                bytes_skipped: record.start - offset,
                reason,
            });
        }
        let first = record.entries[0].sequence;
        if first > expected {
            scan.integrity.push(Integrity::EntriesMissing {
                offset: record.start,
                expected,
                found: first,
            });
        } else if first < expected {
            scan.integrity.push(Integrity::SequenceRegression {
                offset: record.start,
                expected,
                found: first,
            });
            scan.stopped_on_regression = true;
            break;
        }
        expected = record
            .entries
            .last()
            .expect("a record has an entry")
            .sequence
            .wrapping_add(1);
        position = record.end;
        scan.data_end = record.end;
        scan.records.push(record);
    }
    scan.last_sequence = expected.wrapping_sub(1);
    scan
}
