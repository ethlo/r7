//! Startup recovery of segments a stop left unsealed (r7-journal-mmap/README.md §9).
//!
//! An active segment is scanned from the preamble to the end of the file, resuming at the next
//! block boundary after damage, and sealed at the end of the last valid record. Its
//! pre-allocated tail stays: Data End bounds a reader, and shrinking a file a tailer has mapped
//! would fault it. A file that is not a readable segment is set aside as `.corrupt`, never
//! deleted, unless every byte of it is zero.

use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use crate::format::{
    self, ACTIVE_EXTENSION, CORRUPT_EXTENSION, PREAMBLE_SIZE, Preamble, PreambleError, SEALED_EXTENSION, Seal,
};
use crate::reader::{self, Fragments, Integrity};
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
}

/// Seals every `.flux` segment in `dir` and returns what happened, in order.
pub fn recover(dir: &Path) -> io::Result<Vec<Event>> {
    let mut events = Vec::new();
    if !dir.exists() {
        return Ok(events);
    }
    let mut active: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.to_str().is_some_and(|n| n.ends_with(ACTIVE_EXTENSION)))
        .collect();
    active.sort();
    for file in active {
        let name = file
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        match recover_file(&file, &name, &mut events) {
            Ok(()) => {}
            Err(Unreadable(reason)) => quarantine(&file, &name, reason, &mut events),
        }
    }
    Ok(events)
}

struct Unreadable(String);

impl From<io::Error> for Unreadable {
    fn from(e: io::Error) -> Self {
        Unreadable(e.to_string())
    }
}

fn recover_file(file: &Path, name: &str, events: &mut Vec<Event>) -> Result<(), Unreadable> {
    let bytes = fs::read(file)?;
    if bytes.is_empty() {
        // Created and never sized: there are no bytes to have lost
        fs::remove_file(file)?;
        return Ok(());
    }
    let preamble = match Preamble::parse(&bytes) {
        Ok(p) => p,
        Err(PreambleError::TooShort) => {
            return Err(Unreadable(format!(
                "file is shorter than the preamble ({} bytes)",
                bytes.len()
            )));
        }
        Err(PreambleError::Unwritten) if bytes.iter().all(|&b| b == 0) => {
            // A warmed segment no writer took
            fs::remove_file(file)?;
            return Ok(());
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
    let fragments = Fragments::new(&bytes, bytes.len() as u64, preamble.block_size, preamble.codec);
    let scan = reader::scan(&fragments);
    for event in &scan.integrity {
        events.push(Event::Integrity {
            segment: name.to_string(),
            event: event.clone(),
        });
    }
    let records = scan.entry_count();
    if records == 0 {
        if bytes[PREAMBLE_SIZE as usize..].iter().any(|&b| b != 0) {
            return Err(Unreadable(
                "segment holds data after the preamble but no entry could be read from it".into(),
            ));
        }
        fs::remove_file(file)?;
        return Ok(());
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
    stamp_seal(&OpenOptions::new().write(true).open(file)?, &seal)?;
    let sealed = name.replace(ACTIVE_EXTENSION, SEALED_EXTENSION);
    fs::rename(file, file.with_file_name(&sealed))?;
    // Only content counts as discarded: the zero tail of the pre-allocation is not, and what a
    // regression left behind was kept on purpose
    let content_end = bytes
        .iter()
        .rposition(|&b| b != 0)
        .map_or(0, |i| i as u64 + 1)
        .max(scan.data_end);
    let discarded = if scan.stopped_on_regression {
        0
    } else {
        content_end - scan.data_end
    };
    events.push(Event::Recovered {
        segment: sealed,
        data_end: scan.data_end,
        discarded_bytes: discarded,
        records,
    });
    Ok(())
}

/// A `.corrupt` name not already taken: an earlier quarantined copy is never overwritten.
fn quarantine_path(file: &Path) -> PathBuf {
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let first = file.with_file_name(format!("{name}{CORRUPT_EXTENSION}"));
    if !first.exists() {
        return first;
    }
    (2..1000)
        .map(|n| file.with_file_name(format!("{name}{CORRUPT_EXTENSION}.{n}")))
        .find(|p| !p.exists())
        .unwrap_or(first)
}

fn quarantine(file: &Path, name: &str, reason: String, events: &mut Vec<Event>) {
    let target = quarantine_path(file);
    match fs::rename(file, &target) {
        Ok(()) => {
            eprintln!(
                "r7: quarantined unreadable segment {name} as {}: {reason}",
                target.display()
            );
            events.push(Event::Quarantined {
                segment: name.to_string(),
                reason,
            });
        }
        Err(e) => eprintln!("r7: unable to quarantine unreadable segment {name}: {e}"),
    }
}
