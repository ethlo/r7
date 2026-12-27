//! r7's journal on disk: r7f version 2 segments (`r7-journal-mmap/FORMAT.md`), written by
//! shards the way the Java gateway writes them, read back, and recovered after a stop.
//!
//! The FlatBuffer payload of an entry is opaque here; what goes in it is the gateway's.

pub mod format;
pub mod reader;
pub mod recovery;
pub mod segment;
pub mod shard;

pub use reader::{Entry, Integrity, Record, Scan};
pub use shard::{JournalError, Shard, ShardConfig};

use std::io;
use std::path::Path;

/// A segment file read whole, up to its Data End when sealed: its preamble and what a scan
/// found in it.
pub fn read_segment(path: &Path) -> io::Result<(format::Preamble, Scan)> {
    let bytes = std::fs::read(path)?;
    let preamble = format::Preamble::parse(&bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", path.display())))?;
    let limit = preamble.seal.map_or(bytes.len() as u64, |s| s.data_end);
    let scan = reader::scan(&reader::Fragments::new(
        &bytes,
        limit,
        preamble.block_size,
        preamble.codec,
    ));
    Ok((preamble, scan))
}

/// The sealed segments of `dir`, oldest first: by shard, then by segment number.
pub fn sealed_segments(dir: &Path) -> io::Result<Vec<std::path::PathBuf>> {
    let mut segments: Vec<_> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.to_str().is_some_and(|n| n.ends_with(format::SEALED_EXTENSION)))
        .collect();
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
