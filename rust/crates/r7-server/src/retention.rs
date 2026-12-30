//! Deletes the journal's segments once every tailer listed is done with them, or, only where a
//! `ttl` is set, once they are older than that, whether anything read them or not
//! (`storage.retention`).
//!
//! Sealed segments and quarantined ones only. A segment still being written is its shard's,
//! whatever its age.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use r7_config::human_units::format_duration;
use r7_config::server::{Environment, Storage};
use r7_journal::format::{ACTIVE_EXTENSION, CORRUPT_EXTENSION, SEALED_EXTENSION, SegmentName};
use r7_journal::progress::Checkpoints;
use r7_journal::segment;

const INTERVAL: Duration = Duration::from_secs(60);

pub struct Retention {
    journal_dir: PathBuf,
    ttl: Option<Duration>,
    /// Checkpoint directories.
    tailers: Vec<PathBuf>,
    min_age: Duration,
    told: Mutex<Told>,
    /// Apart from `told`, which a sweep holds to its end: a disk that hangs must not hang the
    /// management port as well.
    swept: Mutex<Swept>,
}

/// What the log has said already, not to say it in every sweep.
#[derive(Default)]
struct Told {
    of_progress: bool,
    /// Names that have no age.
    unknown: HashSet<String>,
}

/// What the sweeps have come to, for the management port.
#[derive(Debug, Clone, Default)]
pub struct Swept {
    /// When the last one ended.
    pub at: Option<SystemTime>,
    /// Segments deleted since the gateway started.
    pub deleted: u64,
    /// What the last sweep could not do.
    pub problem: Option<String>,
}

impl Retention {
    pub fn new(config: &Storage, env: Environment<'_>) -> Self {
        let retention = config.retention();
        Self {
            journal_dir: config.work_dir(env).into(),
            ttl: retention.ttl(),
            tailers: retention.tailers().map(PathBuf::from).collect(),
            min_age: retention.min_age(),
            told: Mutex::default(),
            swept: Mutex::default(),
        }
    }

    /// Sweeps now and every minute, or as often as `ttl` when that is shorter, for as long as the
    /// process lives. On a thread of its own: deleting a large file can take the disk a while.
    pub fn run(&self) -> ! {
        let interval = self
            .ttl
            .map_or(INTERVAL, |ttl| ttl.clamp(Duration::from_secs(1), INTERVAL));
        loop {
            self.sweep(now());
            std::thread::sleep(interval);
        }
    }

    /// The sweep before the shards open, which takes space that a full disk does not have. The
    /// caller holds the lock on the directory.
    pub(crate) fn before_open(&self) {
        if self.ttl.is_none() && self.tailers.is_empty() {
            tracing::warn!(
                "Nothing deletes the journal segments in {}, which grow until the disk is full: name the checkpoint directories of the tailers that read them in storage.retention.tailers, or set storage.retention.ttl",
                self.journal_dir.display()
            );
        } else {
            tracing::info!("{}", self.describe());
        }
        self.sweep(now());
    }

    pub fn swept(&self) -> Swept {
        locked(&self.swept).clone()
    }

    /// Deletes what is due at `now`, in epoch milliseconds, and says how many segments that was. One
    /// that cannot be deleted is told and left for the next sweep.
    pub fn sweep(&self, now: i64) -> usize {
        let mut told = locked(&self.told);
        let mut deleted = 0;
        let (progress, mut problem) = self.progress(&mut told);
        // Without either nothing is due, and the directory can be large
        let any_due = self.ttl.is_some() || progress.is_some();
        if any_due && let Err(e) = self.delete(now, progress.as_deref(), &mut told, &mut deleted, &mut problem) {
            let unread = format!("Could not read {}: {e}", self.journal_dir.display());
            tracing::error!("{unread}");
            problem = Some(unread);
        }
        let mut swept = locked(&self.swept);
        swept.at = Some(SystemTime::now());
        swept.deleted += deleted as u64;
        swept.problem = problem;
        deleted
    }

    fn delete(
        &self,
        now: i64,
        progress: Option<&[Checkpoints]>,
        told: &mut Told,
        deleted: &mut usize,
        problem: &mut Option<String>,
    ) -> io::Result<()> {
        for entry in std::fs::read_dir(&self.journal_dir)? {
            let path = entry?.path();
            // The gateway's names are ASCII
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some((stem, sealed)) = reapable(name) else {
                continue;
            };
            let Some(segment) = SegmentName::parse(stem) else {
                if told.unknown.insert(name.to_owned()) {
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
                |tailers: &[Checkpoints]| tailers.iter().all(|t| t.is_done_with(segment.shard, segment.sequence));
            let read = sealed && progress.is_some_and(done);
            let expired = self.ttl.is_some_and(older_than);
            if !(expired || read && older_than(self.min_age)) {
                continue;
            }
            match self.count(&segment).and_then(|()| std::fs::remove_file(&path)) {
                Ok(()) => {
                    if read {
                        tracing::info!("Deleted {name}: every tailer is done with it");
                    } else if self.tailers.is_empty() {
                        tracing::info!("Deleted {name}: older than ttl");
                    } else {
                        tracing::warn!("Deleted {name}: older than ttl, and not read to its end by every tailer");
                    }
                    *deleted += 1;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    let kept = format!("Could not delete {name}, trying again in the next sweep: {e}");
                    tracing::warn!("{kept}");
                    *problem = Some(kept);
                }
            }
        }
        Ok(())
    }

    /// With its number given again, the tailers would take another segment for this one.
    fn count(&self, name: &SegmentName) -> io::Result<()> {
        match (u32::try_from(name.shard), u64::try_from(name.sequence)) {
            (Ok(shard), Ok(sequence)) => segment::count(&self.journal_dir, shard, sequence),
            // No number of the gateway's
            _ => Ok(()),
        }
    }

    /// Every tailer's progress, or why not. Neither when there are no tailers. Without all of them
    /// nothing is proven, and only a ttl deletes.
    fn progress(&self, told: &mut Told) -> (Option<Vec<Checkpoints>>, Option<String>) {
        if self.tailers.is_empty() {
            return (None, None);
        }
        let mut all = Vec::with_capacity(self.tailers.len());
        for tailer in &self.tailers {
            match Checkpoints::read(tailer) {
                Ok(progress) => all.push(progress),
                Err(e) => {
                    let only = self.ttl.map_or("nothing", |_| "by ttl only");
                    let problem = format!("{}; deleting {only} until there is one", unreadable(tailer, &e));
                    if !std::mem::replace(&mut told.of_progress, true) {
                        tracing::warn!("{problem}");
                    }
                    return (None, Some(problem));
                }
            }
        }
        // Only the warning is in the log otherwise, and an operator watching it could not tell
        // whether deleting had started
        if std::mem::replace(&mut told.of_progress, false) {
            tracing::info!(
                "Found a readable checkpoint file in {}; deleting the segments every tailer is done with",
                self.checkpoint_dirs()
            );
        }
        (Some(all), None)
    }

    fn checkpoint_dirs(&self) -> String {
        let tailers: Vec<String> = self.tailers.iter().map(|t| t.display().to_string()).collect();
        tailers.join(" and ")
    }

    fn describe(&self) -> String {
        let read = (!self.tailers.is_empty()).then(|| {
            format!(
                "once {} old and done with by the tailers with checkpoints in {}",
                format_duration(self.min_age),
                self.checkpoint_dirs()
            )
        });
        let expired = self
            .ttl
            .map(|ttl| format!("once older than {}, read or not", format_duration(ttl)));
        let when: Vec<String> = read.into_iter().chain(expired).collect();
        format!(
            "Deleting the journal segments in {} {}",
            self.journal_dir.display(),
            when.join(", or ")
        )
    }
}

fn now() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(now.as_millis()).unwrap_or(i64::MAX)
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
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
