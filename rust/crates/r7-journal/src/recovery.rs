//! Startup recovery of segments a stop left unsealed (design/journal-storage.md §9).
//!
//! An active segment is scanned from the preamble to the end of the file, resuming at the next
//! block boundary after damage, and sealed at the end of the last valid record. Its
//! pre-allocated tail stays: Data End bounds a reader, and shrinking a file a tailer has mapped
//! would fault it. A file that is not a readable segment is set aside as `.corrupt`, never
//! deleted, unless every byte of it is zero.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use crate::format::{
    self, ACTIVE_EXTENSION, CORRUPT_EXTENSION, PREAMBLE_SIZE, Preamble, PreambleError, SEALED_EXTENSION, Seal,
    SegmentName,
};
use crate::reader::{self, Fragments, Integrity, Tail};
use crate::segment::stamp_seal;

/// What recovery did, for the caller to report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Integrity {
        segment: String,
        event: Integrity,
    },
    Recovered {
        segment: String,
        data_end: u64,
        discarded_bytes: u64,
        records: u64,
    },
    Quarantined {
        segment: String,
        reason: String,
    },
    /// A segment that was written to and came back empty, as after a power loss. It is deleted, and
    /// how much it held is not known.
    CameBackEmpty {
        segment: String,
    },
}

/// Seals every `.flux` segment in `dir` and returns what happened, in order.
pub fn recover(dir: &Path) -> io::Result<Vec<Event>> {
    let mut events = Vec::new();
    if !dir.exists() {
        return Ok(events);
    }
    // Each shard's newest file and newest one in use. The writer creates the next file only once the
    // one before it has a preamble, and starts on it only once that one is full
    let mut newest: HashMap<i32, (i64, Option<i64>)> = HashMap::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str().and_then(segment_name) {
            let (file, used) = newest.entry(name.shard).or_insert((name.sequence, None));
            *file = name.sequence.max(*file);
            if !is_blank(&entry.path()) {
                *used = Some(name.sequence).max(*used);
            }
        }
    }
    let mut active = Vec::new();
    for path in crate::files_ending_in(dir, ACTIVE_EXTENSION)? {
        // Not is_file(), which takes a file it cannot look at for something else
        if fs::metadata(&path)?.is_file() {
            active.push(path);
        }
    }
    active.sort();
    for file in active {
        let name = file
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        match recover_file(&file, &name, &mut events) {
            Ok(Found::Data) => {}
            Ok(Found::Empty { started }) => {
                // One with a preamble and nothing else may be all an idle shard had, unless the
                // next one is in use, which the one after that shows as well
                let written = segment_name(&name).is_some_and(|n| {
                    newest.get(&n.shard).is_some_and(|&(file, used)| {
                        used.is_some_and(|used| used > n.sequence)
                            || file > n.sequence.saturating_add(i64::from(started))
                    })
                });
                if written {
                    events.push(Event::CameBackEmpty { segment: name });
                }
            }
            Err(Unreadable(reason)) => quarantine(&file, &name, reason, &mut events),
        }
    }
    Ok(events)
}

struct Unreadable(String);

enum Found {
    /// Entries, or what may have been some.
    Data,
    /// Nothing, and the file is gone; `started` when it had a preamble.
    Empty { started: bool },
}

/// Whether a file is as one no writer took: only an active one, and nothing in it. Of one that
/// cannot be read nothing else is known.
fn is_blank(path: &Path) -> bool {
    if path.extension().is_none_or(|e| e != &ACTIVE_EXTENSION[1..]) {
        return false;
    }
    File::open(path)
        .and_then(|file| {
            let size = file.metadata()?.len();
            // The preamble first: what is after the last entry is long, and read from its end
            Ok(all_zero(&file, 0, size.min(PREAMBLE_SIZE))? && all_zero(&file, 0, size)?)
        })
        .unwrap_or(true)
}

/// Of an active, a sealed or a quarantined segment.
fn segment_name(file_name: &str) -> Option<SegmentName> {
    SegmentName::parse(file_name.split('.').next()?)
}

impl From<io::Error> for Unreadable {
    fn from(e: io::Error) -> Self {
        Unreadable(e.to_string())
    }
}

/// Whether `[from, to)` of `file` is all zero, read a block at a time.
fn all_zero(file: &File, from: u64, to: u64) -> io::Result<bool> {
    Ok(last_content_end(file, from, to)? == from)
}

/// One past the last non-zero byte in `[from, to)`, or `from` when there is none. Read
/// backwards a block at a time: past a clean stop the answer is near the start of the range.
fn last_content_end(file: &File, from: u64, to: u64) -> io::Result<u64> {
    let mut buf = vec![0u8; 64 * 1024];
    let mut end = to;
    while end > from {
        let start = end.saturating_sub(buf.len() as u64).max(from);
        let piece = &mut buf[..(end - start) as usize];
        file.read_exact_at(piece, start)?;
        if let Some(i) = piece.iter().rposition(|&b| b != 0) {
            return Ok(start + i as u64 + 1);
        }
        end = start;
    }
    Ok(from)
}

fn recover_file(path: &Path, name: &str, events: &mut Vec<Event>) -> Result<Found, Unreadable> {
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    if size == 0 {
        // Created and never sized: there are no bytes to have lost
        fs::remove_file(path)?;
        return Ok(Found::Empty { started: false });
    }
    let mut head = vec![0u8; size.min(PREAMBLE_SIZE) as usize];
    file.read_exact_at(&mut head, 0)?;
    let preamble = match Preamble::parse(&head) {
        Ok(p) => p,
        Err(PreambleError::TooShort) => {
            return Err(Unreadable(format!("file is shorter than the preamble ({size} bytes)")));
        }
        Err(PreambleError::Unwritten) if all_zero(&file, 0, size)? => {
            fs::remove_file(path)?;
            return Ok(Found::Empty { started: false });
        }
        Err(PreambleError::Unwritten) => {
            return Err(Unreadable(
                "preamble is unwritten but the file is not empty — its header was lost while later data survived"
                    .into(),
            ));
        }
        Err(PreambleError::Magic(m)) => {
            return Err(Unreadable(format!(
                "bad file magic 0x{m:08X} (expected 0x{:08X})",
                format::MAGIC
            )));
        }
        Err(PreambleError::Version(v)) => {
            return Err(Unreadable(format!(
                "unsupported format version {v} (this build writes and reads version {})",
                format::VERSION
            )));
        }
        Err(PreambleError::BlockSize(b)) => return Err(Unreadable(format!("invalid block size {b}"))),
        Err(PreambleError::Codec(c)) => return Err(Unreadable(format!("unsupported codec {c}"))),
    };
    let sealed = name.replace(ACTIVE_EXTENSION, SEALED_EXTENSION);
    if let Some(seal) = preamble.seal {
        // Its writer sealed it and stopped before the rename. The seal is the writer's own
        // account, the proof of what it wrote: kept as it is, for the reader to check against
        fs::rename(path, path.with_file_name(&sealed))?;
        events.push(Event::Recovered {
            segment: sealed,
            data_end: seal.data_end,
            discarded_bytes: 0,
            records: seal.entry_count,
        });
        return Ok(Found::Data);
    }
    let fragments = Fragments::new(&file, size, preamble.block_size, preamble.codec);
    let scan = reader::scan(&fragments, Tail::Uncommitted, |_| {});
    if let Some(e) = fragments.take_failure() {
        // Bytes that could not be read are not damage: sealing at what was read would hide
        // entries that may read again later. Quarantined, it is kept and read once it can be.
        return Err(Unreadable(format!("segment could not be read: {e}")));
    }
    for event in &scan.integrity {
        events.push(Event::Integrity {
            segment: name.to_string(),
            event: event.clone(),
        });
    }
    let records = scan.entry_count;
    if records == 0 {
        if !all_zero(&file, PREAMBLE_SIZE, size)? {
            return Err(Unreadable(
                "segment holds data after the preamble but no entry could be read from it".into(),
            ));
        }
        fs::remove_file(path)?;
        return Ok(Found::Empty { started: true });
    }
    let seal = Seal {
        entry_count: records,
        last_sequence: scan.last_sequence,
        data_end: scan.data_end,
        flags: if scan.stopped_on_regression {
            format::SEAL_FLAG_RETAIN
        } else {
            0
        },
    };
    // Only content counts as discarded: the zero tail of the pre-allocation is not, and what a
    // regression left behind was kept on purpose. Read before the seal goes on: a file whose
    // rest cannot be read is quarantined as it was, not sealed short of it
    let discarded = if scan.stopped_on_regression {
        0
    } else {
        last_content_end(&file, scan.data_end, size)? - scan.data_end
    };
    stamp_seal(&OpenOptions::new().write(true).open(path)?, &seal)?;
    fs::rename(path, path.with_file_name(&sealed))?;
    events.push(Event::Recovered {
        segment: sealed,
        data_end: scan.data_end,
        discarded_bytes: discarded,
        records,
    });
    Ok(Found::Data)
}

/// A `.corrupt` name not already taken: an earlier quarantined copy is never overwritten.
fn quarantine_path(file: &Path) -> Option<PathBuf> {
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    std::iter::once(format!("{name}{CORRUPT_EXTENSION}"))
        .chain((2..1000).map(|n| format!("{name}{CORRUPT_EXTENSION}.{n}")))
        .map(|candidate| file.with_file_name(candidate))
        .find(|p| !p.exists())
}

fn quarantine(file: &Path, name: &str, reason: String, events: &mut Vec<Event>) {
    let Some(target) = quarantine_path(file) else {
        tracing::error!(
            "unable to quarantine unreadable segment {name}: every .corrupt name for it is taken; leaving it in place ({reason})"
        );
        return;
    };
    // A hard link fails rather than replace a file that appeared in between
    match fs::hard_link(file, &target).and_then(|()| fs::remove_file(file)) {
        Ok(()) => {
            tracing::warn!(
                "quarantined unreadable segment {name} as {}: {reason}",
                target.display()
            );
            events.push(Event::Quarantined {
                segment: name.to_string(),
                reason,
            });
        }
        Err(e) => tracing::error!("unable to quarantine unreadable segment {name}: {e}"),
    }
}
