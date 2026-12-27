//! r7's journal on disk: r7f version 2 segments (`r7-journal-mmap/FORMAT.md`), written by
//! shards the way the Java gateway writes them, read back, and recovered after a stop.
//!
//! The FlatBuffer payload of an entry is opaque here; what goes in it is the gateway's.

pub mod events;
pub mod format;
pub mod journal;
pub mod progress;
pub mod reader;
pub mod recovery;
pub mod segment;
pub mod shard;

pub use journal::{Journal, JournalConfig};
pub use reader::{Entry, Integrity, Record, Scan};
pub use shard::{JournalError, Shard, ShardConfig, Waiting};

use std::io;
use std::path::Path;

/// A sealed segment read as the tailer reads one: up to its Data End, damage at the end
/// reported, and the seal record checked against what was decoded.
pub struct SegmentRead {
    pub preamble: format::Preamble,
    pub records: Vec<Record>,
    pub scan: Scan,
}

pub fn read_segment(path: &Path) -> io::Result<SegmentRead> {
    let file = std::fs::File::open(path)?;
    let size = reader::Source::len(&file);
    let mut head = vec![0; size.min(format::PREAMBLE_SIZE) as usize];
    reader::Source::read_at(&file, &mut head, 0)?;
    let preamble = format::Preamble::parse(&head)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", path.display())))?;
    let mut integrity = Vec::new();
    let limit = match preamble.seal {
        Some(seal) if seal.data_end < format::PREAMBLE_SIZE || seal.data_end > size => {
            // Lost after it was sealed: nothing inside the file could show it
            integrity.push(Integrity::CorruptRegion {
                offset: seal.data_end.min(size),
                bytes_skipped: seal.data_end.saturating_sub(size),
                reason: "declared data end lies outside the file".into(),
            });
            size
        }
        Some(seal) => seal.data_end,
        None => size,
    };
    let mut records = Vec::new();
    let fragments = reader::Fragments::new(&file, limit, preamble.block_size, preamble.codec);
    let mut scan = reader::scan(&fragments, reader::Tail::Final, |record| records.push(record));
    if let Some(e) = fragments.take_failure() {
        return Err(e);
    }
    integrity.append(&mut scan.integrity);
    match preamble.seal {
        None => integrity.push(Integrity::CorruptRegion {
            offset: 0,
            bytes_skipped: 0,
            reason: "sealed segment carries no seal record".into(),
        }),
        Some(seal) if seal.last_sequence > scan.last_sequence => integrity.push(Integrity::EntriesMissing {
            offset: 0,
            expected: scan.last_sequence.wrapping_add(1),
            found: seal.last_sequence.wrapping_add(1),
        }),
        Some(seal) if seal.last_sequence < scan.last_sequence => integrity.push(Integrity::CorruptRegion {
            offset: 0,
            bytes_skipped: 0,
            reason: format!(
                "seal record says last entry #{} but #{} was decoded",
                seal.last_sequence, scan.last_sequence
            ),
        }),
        Some(_) => {}
    }
    scan.integrity = integrity;
    Ok(SegmentRead {
        preamble,
        records,
        scan,
    })
}

/// The files of `dir` whose name ends in `extension`. An entry that cannot be read is an error: a
/// list without it would pass for a whole one.
fn files_ending_in(dir: &Path, extension: &str) -> io::Result<Vec<std::path::PathBuf>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        // The name alone, and as bytes: the directories above it need not be UTF-8
        let name = path.file_name().map(|n| n.as_encoded_bytes()).unwrap_or_default();
        if name.ends_with(extension.as_bytes()) {
            files.push(path);
        }
    }
    Ok(files)
}

/// The sealed segments of `dir`, oldest first: by shard, then by segment number.
pub fn sealed_segments(dir: &Path) -> io::Result<Vec<std::path::PathBuf>> {
    let mut segments = files_ending_in(dir, format::SEALED_EXTENSION)?;
    let key = |p: &std::path::PathBuf| {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
        let parts: Vec<u64> = name.split(['-', '.']).filter_map(|s| s.parse().ok()).collect();
        (
            parts.first().copied().unwrap_or(0),
            parts.get(2).copied().unwrap_or(0),
            name,
        )
    };
    segments.sort_by_key(key);
    Ok(segments)
}
