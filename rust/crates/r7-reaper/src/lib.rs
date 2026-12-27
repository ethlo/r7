//! Deletes the journal's segments: once they are older than `ttl`, whether anything read them or
//! not, or earlier once every tailer listed is done with them.
//!
//! Sealed segments and quarantined ones only. A segment still being written is the gateway's,
//! whatever its age: from here an abandoned one looks the same as one of a quiet shard.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use r7_config::reaper::ReaperConfig;
use r7_journal::format::{ACTIVE_EXTENSION, CORRUPT_EXTENSION, SEALED_EXTENSION, SegmentName};
use r7_journal::progress::Progress;

pub struct Reaper {
    journal_dir: PathBuf,
    ttl: Duration,
    /// Checkpoint directories.
    tailers: Vec<PathBuf>,
    min_age: Duration,
    warned_of_progress: bool,
    /// Names already told to have no age.
    unknown: HashSet<String>,
}

impl Reaper {
    pub fn new(config: &ReaperConfig) -> Reaper {
        Reaper {
            journal_dir: config.journal_dir().into(),
            ttl: config.ttl(),
            tailers: config.tailers().map(PathBuf::from).collect(),
            min_age: config.min_age(),
            warned_of_progress: false,
            unknown: HashSet::new(),
        }
    }

    /// Deletes what is due at `now`, in epoch milliseconds, and says how many segments that was. One
    /// that cannot be deleted is told and left for the next sweep.
    pub fn sweep(&mut self, now: i64) -> io::Result<usize> {
        let entries = match std::fs::read_dir(&self.journal_dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                tracing::info!("There is no journal directory {} (yet)", self.journal_dir.display());
                return Ok(0);
            }
            entries => entries?,
        };
        let progress = self.progress();
        let mut deleted = 0;
        for entry in entries {
            let path = entry?.path();
            // The gateway's names are ASCII
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some((stem, sealed)) = reapable(name) else {
                continue;
            };
            let Some(segment) = SegmentName::parse(stem) else {
                if self.unknown.insert(name.to_owned()) {
                    tracing::warn!("The name of {name} does not say how old it is; leaving it alone");
                }
                continue;
            };
            let older_than = |age: Duration| {
                // Never the file's own time, which a restore or a copy sets anew
                let time = segment.last_event.unwrap_or(segment.created);
                i128::from(now) - i128::from(time) > age.as_millis().cast_signed()
            };
            // A quarantined segment is never done with: nothing reads it
            let done =
                |tailers: &Vec<Progress>| tailers.iter().all(|t| t.is_done_with(segment.shard, segment.sequence));
            let why = if older_than(self.ttl) {
                "older than ttl"
            } else if sealed && older_than(self.min_age) && progress.as_ref().is_some_and(done) {
                "every tailer is done with it"
            } else {
                continue;
            };
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    tracing::info!("Deleted {name}: {why}");
                    deleted += 1;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => tracing::error!("Could not delete {name}, trying again in the next sweep: {e}"),
            }
        }
        Ok(deleted)
    }

    /// Every tailer's progress. `None` when there are none, or one of them cannot be read: without
    /// all of them nothing is proven, and only age counts.
    fn progress(&mut self) -> Option<Vec<Progress>> {
        if self.tailers.is_empty() {
            return None;
        }
        let mut all = Vec::with_capacity(self.tailers.len());
        for tailer in &self.tailers {
            match Progress::read(tailer) {
                Ok(progress) => all.push(progress),
                Err(e) => {
                    if !self.warned_of_progress {
                        self.warned_of_progress = true;
                        tracing::warn!("{}; deleting by age only until there is one", unreadable(tailer, &e));
                    }
                    return None;
                }
            }
        }
        self.warned_of_progress = false;
        Some(all)
    }
}

fn unreadable(tailer: &Path, e: &io::Error) -> String {
    format!("No readable checkpoint file in {} ({e})", tailer.display())
}

/// The name without its extensions, and whether it is of a sealed segment rather than of a
/// quarantined one, sealed or not. `None` for any other file.
fn reapable(name: &str) -> Option<(&str, bool)> {
    if !name.starts_with("shard-") {
        return None;
    }
    if let Some(stem) = name.strip_suffix(SEALED_EXTENSION) {
        return Some((stem, true));
    }
    // `.corrupt`, or `.corrupt.<n>` where that name was taken
    let (quarantined, number) = name.rsplit_once(CORRUPT_EXTENSION)?;
    let numbered = number.strip_prefix('.');
    if !(number.is_empty() || numbered.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))) {
        return None;
    }
    let sealed = quarantined.strip_suffix(SEALED_EXTENSION);
    Some((
        sealed
            .or_else(|| quarantined.strip_suffix(ACTIVE_EXTENSION))
            .unwrap_or(quarantined),
        false,
    ))
}
