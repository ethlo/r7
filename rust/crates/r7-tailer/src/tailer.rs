//! Following a journal directory: which segment to read next and from where, across rotations and
//! restarts.
//!
//! A tailer never deletes, renames or writes anything in the journal directory; the gateway owns
//! it, and retention is the gateway's. What it has read is in `.r7_checkpoints` in a directory of
//! its own, which is how more than one tailer can follow the same journal.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use r7_journal::format::{self, PREAMBLE_SIZE, Preamble, SegmentName};
use r7_journal::progress::{self, Checkpoints, Open, Progress};
use r7_journal::reader::{Fragments, ReadAhead};
use r7_journal::segment::SIGNAL_MAGIC;

use crate::event::Event;
use crate::exchange::{ExchangeListener, Refusal};
use crate::integrity::{Integrity, Silent};
use crate::pass::{self, EventSink, Pass, Passed};
use crate::reassembly::{Origin, Reassembler, ReassemblyOptions, Resume, Start};

const FIRST_SEQUENCE: i64 = format::FIRST_SEQUENCE as i64;

/// How long the directory is not listed while every shard is just being followed. Rotation is
/// seen in the segment itself; this is for what is not, as a gateway restarted with more shards.
const RELIST_INTERVAL: Duration = Duration::from_secs(5);
/// How often moving read positions alone are written. A hard kill delivers again what completed
/// since. Anything else about a segment is written at once.
const SAVE_INTERVAL: Duration = Duration::from_secs(1);

const SPIN: Duration = Duration::from_micros(20);
const FIRST_PARK: Duration = Duration::from_micros(10);
const LONGEST_PARK: Duration = Duration::from_millis(1);

/// Asks a tailer to stop, from another thread.
#[derive(Clone, Default)]
pub struct Stop(Arc<(Mutex<bool>, Condvar)>);

impl Stop {
    pub fn stop(&self) {
        *self.0.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.0.1.notify_all();
    }

    pub fn is_stopped(&self) -> bool {
        *self.0.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Sleeps for `duration`, or until stopped.
    pub fn sleep(&self, duration: Duration) {
        let stopped = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        drop(self.0.1.wait_timeout_while(stopped, duration, |stopped| !*stopped));
    }
}

/// Nothing read: the first entry must be the first, or something before it is lost.
const START: Progress = Progress::Reading {
    offset: 0,
    next_sequence: FIRST_SEQUENCE,
};

/// A segment's shard and sequence: the same before and after sealing.
type Key = (i32, i64);

/// A segment as its file name says.
#[derive(Clone, Debug)]
struct Segment {
    path: PathBuf,
    name: String,
    shard: i32,
    sequence: i64,
    named_active: bool,
}

impl Segment {
    /// `None` for a name that gives the segment no place in the stream.
    fn of(path: PathBuf, name: String) -> Option<Segment> {
        let named_active = name.ends_with(format::ACTIVE_EXTENSION);
        let stem = name
            .strip_suffix(format::ACTIVE_EXTENSION)
            .or_else(|| name.strip_suffix(format::SEALED_EXTENSION))?;
        let SegmentName { shard, sequence, .. } = SegmentName::parse(stem)?;
        Some(Segment {
            path,
            name,
            shard,
            sequence,
            named_active,
        })
    }

    fn key(&self) -> Key {
        (self.shard, self.sequence)
    }

    /// Sealed is what the seal magic says, not the name: the writer renames only after an fsync, and
    /// until then the shard's next segment would go unread.
    fn is_active(&self, preamble: &Preamble) -> bool {
        self.named_active && preamble.seal.is_none()
    }
}

/// What a tick did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tick {
    /// The consumer refused an exchange: another tick at once would only be refused again.
    pub stalled: bool,
    /// The checkpoints could not be written, and are written again by the next tick.
    pub unsaved: bool,
}

pub struct Tailer<L, I> {
    dir: PathBuf,
    checkpoint_file: PathBuf,
    reassembler: Reassembler<L>,
    integrity: I,
    stop: Stop,
    checkpoints: BTreeMap<Key, Progress>,
    saved: BTreeMap<Key, Progress>,
    saved_open: BTreeMap<i32, Resume>,
    saved_at: Option<Instant>,
    /// Exchanges open when the checkpoints were last written by an earlier run. Until their entries
    /// could be read again they are written again, and nothing else of their shard is read.
    owed: BTreeMap<i32, Resume>,
    /// Active segments, kept open: the writer allocates one at its full size and a rename does not
    /// matter to an open file.
    open: HashMap<Key, (PathBuf, File)>,
    /// The active segment of every shard, when the last listing found nothing else to read. The
    /// ticks after it read these without listing.
    followed: Option<Vec<Segment>>,
    listed_at: Instant,
    signals: BTreeMap<PathBuf, File>,
    /// Their counts when the last tick began, `None` for one found during it.
    signals_seen: Vec<Option<u64>>,
    /// Where damage in an active segment was last told about, once rather than on every tick.
    damage_told: HashMap<Key, u64>,
    /// Sealed files whose names give them no place in the stream.
    unplaced: BTreeSet<String>,
    saved_unplaced: BTreeSet<String>,
}

impl<L: ExchangeListener, I: Integrity> Tailer<L, I> {
    /// Follows the journal in `dir`, carrying on from the checkpoints in `checkpoint_dir`.
    pub fn open(
        dir: &Path,
        checkpoint_dir: &Path,
        listener: L,
        integrity: I,
        options: ReassemblyOptions,
        stop: Stop,
    ) -> io::Result<Tailer<L, I>> {
        std::fs::create_dir_all(checkpoint_dir)?;
        let mut tailer = Tailer {
            dir: dir.to_path_buf(),
            checkpoint_file: checkpoint_dir.join(progress::FILE_NAME),
            reassembler: Reassembler::new(listener, options),
            integrity,
            stop,
            checkpoints: BTreeMap::new(),
            saved: BTreeMap::new(),
            saved_open: BTreeMap::new(),
            saved_at: None,
            owed: BTreeMap::new(),
            open: HashMap::new(),
            followed: None,
            listed_at: Instant::now(),
            signals: BTreeMap::new(),
            signals_seen: Vec::new(),
            damage_told: HashMap::new(),
            unplaced: BTreeSet::new(),
            saved_unplaced: BTreeSet::new(),
        };
        tailer.load()?;
        Ok(tailer)
    }

    pub fn reassembler(&self) -> &Reassembler<L> {
        &self.reassembler
    }

    pub fn listener_mut(&mut self) -> &mut L {
        self.reassembler.listener_mut()
    }

    /// Reads whatever is new, once. An error is an I/O one; what was read before it is
    /// checkpointed, and the next tick carries on.
    pub fn tick(&mut self) -> io::Result<Tick> {
        self.signals_seen = self.signals.values().map(read_signal).collect();
        let mut tick = Tick::default();
        let orphans = |r: &Reassembler<L>| (r.counts().orphaned_ends, r.counts().orphaned_bodies);
        let before = orphans(&self.reassembler);
        let read = self.read_new(&mut tick);
        self.reassembler.sweep();
        let after = orphans(&self.reassembler);
        if after != before {
            // After a hard kill of the gateway or this tailer it is the only trace of what was lost
            tracing::error!(
                "{} exchange end(s) and {} body piece(s) came with no start event: those exchanges are lost. \
                 Expected when starting mid-stream, suspicious otherwise",
                after.0 - before.0,
                after.1 - before.1
            );
        }
        // Even after an error: what was delivered must not be delivered again
        let due = self.saved_at.is_none_or(|at| at.elapsed() >= SAVE_INTERVAL);
        if due || self.segment_state_changed() {
            tick.unsaved = !self.save();
        }
        read.map(|()| tick)
    }

    /// Writes the checkpoints a last time. Exchanges still open are completed by the next run,
    /// which reads their entries again.
    pub fn shutdown(&mut self) {
        self.save();
    }

    fn read_new(&mut self, tick: &mut Tick) -> io::Result<()> {
        if self.owed.is_empty()
            && self.listed_at.elapsed() < RELIST_INTERVAL
            && let Some(followed) = self.followed.take()
        {
            let sealed = |s: &Segment| self.open.get(&s.key()).is_none_or(|(_, file)| has_seal_magic(file));
            if !followed.iter().any(sealed) {
                let mut result = Ok(());
                for segment in &followed {
                    if let Err(e) = self.read_segment(segment, tick) {
                        result = Err(e);
                    }
                }
                self.followed = Some(followed);
                return result;
            }
        }
        self.followed = None;
        self.read_listed(tick)
    }

    fn read_listed(&mut self, tick: &mut Tick) -> io::Result<()> {
        // Before reading: what a segment's rotation adds after the listing is the next one's
        let mut segments: BTreeMap<Key, Segment> = BTreeMap::new();
        let mut unplaced = BTreeSet::new();
        let mut signals = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with("shard-") && name.ends_with(".ctl") {
                signals.push(entry.path());
            }
            if !name.ends_with(format::ACTIVE_EXTENSION) && !name.ends_with(format::SEALED_EXTENSION) {
                continue;
            }
            let Some(segment) = Segment::of(entry.path(), name.clone()) else {
                // Without a shard and a sequence it has no place among the others, and guessing at
                // one could put together exchanges that never happened. An active one may be a
                // writer's.
                if name.ends_with(format::SEALED_EXTENSION) {
                    let reason = "the file name carries no shard and sequence, so the segment has no position in \
                                  the stream and cannot be replayed in order";
                    if !self.unplaced.contains(&name) {
                        self.integrity.segment_quarantined(&name, reason);
                    }
                    unplaced.insert(name);
                }
                continue;
            };
            match segments.get(&segment.key()) {
                // Seen on either side of its rename: the sealed one
                Some(known) if known.named_active <= segment.named_active => {}
                _ => {
                    segments.insert(segment.key(), segment);
                }
            }
        }
        self.unplaced = unplaced;
        let segments: Vec<Segment> = segments.into_values().collect();

        let mut result = self.reopen_exchanges(&segments);

        // A shard is not read past a segment that is not finished: an exchange's end in the next one
        // would come before its start, and be lost with nothing wrong in the journal.
        let mut unfinished: BTreeMap<i32, &Segment> = BTreeMap::new();
        for segment in &segments {
            if unfinished.contains_key(&segment.shard) || self.owed.contains_key(&segment.shard) {
                continue;
            }
            let finished = self.read_segment(segment, tick).unwrap_or_else(|e| {
                result = Err(e);
                false
            });
            let given_up = self
                .checkpoints
                .get(&segment.key())
                .is_some_and(|read| matches!(read, Progress::Undelivered {} | Progress::Unreadable {}));
            if !finished && !given_up {
                unfinished.insert(segment.shard, segment);
            }
        }
        result?;

        // Only now is it known which segments are gone. A checkpoint that outlives its segment
        // would be applied to another one of the same number.
        let on_disk: HashSet<Key> = segments.iter().map(Segment::key).collect();
        self.checkpoints.retain(|key, _| on_disk.contains(key));
        let active: HashSet<Key> = segments.iter().filter(|s| s.named_active).map(Segment::key).collect();
        self.open.retain(|key, _| active.contains(key));
        self.damage_told.retain(|key, _| active.contains(key));
        let shards: HashSet<i32> = segments.iter().map(|s| s.shard).collect();
        let following = !shards.is_empty() && unfinished.len() == shards.len();
        self.followed = (following && unfinished.values().all(|s| s.named_active))
            .then(|| unfinished.into_values().cloned().collect());
        self.listed_at = Instant::now();
        self.watch_signals(signals);
        Ok(())
    }

    /// Reads on in one segment. Returns whether it is done with: read to its end and delivered.
    fn read_segment(&mut self, segment: &Segment, tick: &mut Tick) -> io::Result<bool> {
        let (from, expected) = match self.checkpoints.get(&segment.key()) {
            Some(Progress::Finished {}) => return Ok(true),
            Some(Progress::Undelivered {}) => return Ok(false),
            Some(&Progress::Reading { offset, next_sequence }) => (offset, next_sequence),
            None | Some(Progress::Unreadable {}) => (0, FIRST_SEQUENCE),
        };
        let kept = self
            .open
            .remove(&segment.key())
            .filter(|(path, _)| *path == segment.path);
        let file = match kept
            .map(|(_, file)| Ok(file))
            .unwrap_or_else(|| File::open(&segment.path))
        {
            Ok(file) => file,
            // Deleted since the listing, as the gateway may
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(named(&segment.path, e)),
        };
        let read = self.read_file(segment, &file, from, expected, tick);
        if segment.named_active {
            self.open.insert(segment.key(), (segment.path.clone(), file));
        }
        read.map_err(|e| named(&segment.path, e))
    }

    fn read_file(
        &mut self,
        segment: &Segment,
        file: &File,
        from: u64,
        expected: i64,
        tick: &mut Tick,
    ) -> io::Result<bool> {
        let size = file.metadata()?.len();
        let from = from.max(PREAMBLE_SIZE);
        let mut head = vec![0; size.min(PREAMBLE_SIZE) as usize];
        file.read_exact_at(&mut head, 0)?;
        let preamble = match Preamble::parse(&head) {
            Ok(preamble) => preamble,
            // The writer allocates the next segment before it needs it, and then stamps it
            Err(_) if segment.named_active => return Ok(false),
            Err(problem) => {
                self.quarantine(segment, &problem.to_string());
                return Ok(false);
            }
        };
        if self.checkpoints.get(&segment.key()) == Some(&Progress::Unreadable {}) {
            tracing::info!("Segment {} can be read now; reading it", segment.name);
            self.checkpoints.insert(segment.key(), START);
        }
        let active = segment.is_active(&preamble);
        let mut limit = size;
        if let Some(seal) = preamble.seal
            && !active
        {
            if seal.data_end < PREAMBLE_SIZE || seal.data_end > size {
                // Cut short after it was sealed, which nothing else in the file could show
                self.integrity.corrupt_region(
                    &segment.name,
                    seal.data_end.min(size),
                    seal.data_end.saturating_sub(size),
                    "declared data end lies outside the file",
                );
            } else {
                limit = seal.data_end.max(from.min(size));
            }
        }
        let from = from.min(limit);

        let mut passed = self.pass(segment, file, size, limit, &preamble, from, Some(expected), active);
        if passed.damaged.is_some() {
            // The bytes may have been caught between two of the writer's: look at them again
            let expected = passed.next_sequence.or(Some(expected));
            let again = self.pass(segment, file, size, limit, &preamble, passed.position, expected, active);
            passed = Passed {
                next_sequence: again.next_sequence.or(passed.next_sequence),
                undelivered: passed.undelivered + again.undelivered,
                ..again
            };
        }
        if let Some((offset, problem)) = &passed.damaged
            && self.damage_told.insert(segment.key(), *offset) != Some(*offset)
        {
            self.integrity.damaged_while_written(&segment.name, *offset, problem);
        }
        tick.stalled |= passed.stalled;

        let next_sequence = passed.next_sequence.unwrap_or(expected);
        let finished = !active && passed.failure.is_none() && passed.position == limit;
        let progress = if finished {
            self.check_against_seal(segment, &preamble, next_sequence);
            let kept_back = preamble.seal.is_some_and(|s| s.flags & format::SEAL_FLAG_RETAIN != 0);
            if passed.undelivered > 0 || kept_back {
                // Recovery hides what it could not place past the data end, so reading what is
                // before it says nothing about it
                tracing::error!(
                    "Segment {} holds readable entries that were not delivered; it will not be deleted. \
                     Inspect it, and remove it by hand once they are accounted for",
                    segment.name
                );
                Progress::Undelivered {}
            } else {
                Progress::Finished {}
            }
        } else {
            Progress::Reading {
                offset: passed.position,
                next_sequence,
            }
        };
        self.checkpoints.insert(segment.key(), progress);
        match passed.failure {
            Some(e) => Err(e),
            None => Ok(progress == Progress::Finished {}),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn pass(
        &mut self,
        segment: &Segment,
        file: &File,
        size: u64,
        limit: u64,
        preamble: &Preamble,
        from: u64,
        expected: Option<i64>,
        active: bool,
    ) -> Passed {
        let source = ReadAhead::new(file, size);
        let fragments = Fragments::new(&source, limit, preamble.block_size, preamble.codec);
        let stop = &self.stop;
        let pass = Pass {
            segment: &segment.name,
            from,
            expected,
            until: None,
            active,
            interrupted: &|| stop.is_stopped(),
        };
        let reassembler = &mut self.reassembler;
        pass::read(
            &fragments,
            &pass,
            &mut self.integrity,
            &mut InSegment::of(reassembler, segment),
        )
    }

    /// Compares the last entry read with the last the seal record says was written.
    fn check_against_seal(&mut self, segment: &Segment, preamble: &Preamble, next_sequence: i64) {
        let Some(seal) = preamble.seal else {
            self.integrity
                .corrupt_region(&segment.name, 0, 0, "sealed segment carries no seal record");
            return;
        };
        let recorded = i64::from(seal.last_sequence as i32);
        let read = next_sequence - 1;
        if read < recorded {
            self.integrity.entries_missing(&segment.name, 0, read + 1, recorded + 1);
        } else if read > recorded {
            let reason = format!("seal record says last entry #{recorded} but #{read} was decoded");
            self.integrity.corrupt_region(&segment.name, 0, 0, &reason);
        }
    }

    fn quarantine(&mut self, segment: &Segment, reason: &str) {
        // Told once, however often it is looked at
        if self.checkpoints.insert(segment.key(), Progress::Unreadable {}) != Some(Progress::Unreadable {}) {
            self.integrity.segment_quarantined(&segment.name, reason);
        }
    }

    /// Puts together again what an earlier run had open: each shard is read from the first entry of
    /// its oldest open exchange to its checkpoint, for those exchanges only. Damage there was
    /// reported by that run. After an I/O error or a stop the
    /// shard's exchanges stay owed.
    fn reopen_exchanges(&mut self, segments: &[Segment]) -> io::Result<()> {
        let mut result = Ok(());
        for (shard, resume) in std::mem::take(&mut self.owed) {
            self.reassembler.rebuild(Some(resume.request_ids.clone()));
            let replayed = self.replay_shard(segments, shard, resume.from);
            self.reassembler.rebuild(None);
            if replayed.is_err() || self.stop.is_stopped() {
                self.reassembler.forget(&resume.request_ids);
                self.owed.insert(shard, resume);
                result = result.and(replayed);
                continue;
            }
            let ids = &resume.request_ids;
            let rebuilt = ids.iter().filter(|id| self.reassembler.is_open(id)).count();
            if rebuilt < ids.len() {
                tracing::error!(
                    "Could not rebuild {} exchange(s) that were open at the last checkpoint of shard {shard}: segment {} \
                     or a later one is gone or unreadable. They are lost",
                    ids.len() - rebuilt,
                    resume.from.segment
                );
            }
        }
        result
    }

    fn replay_shard(&mut self, segments: &[Segment], shard: i32, from: Start) -> io::Result<()> {
        let mut of_shard = segments
            .iter()
            .filter(|s| s.shard == shard && s.sequence >= from.segment)
            .peekable();
        // Without its first segment nothing after it is whole
        if of_shard.peek().is_none_or(|s| s.sequence != from.segment) {
            return Ok(());
        }
        for segment in of_shard {
            let Some(read) = self.checkpoints.get(&segment.key()).copied() else {
                break;
            };
            if read == (Progress::Unreadable {}) {
                continue;
            }
            let from = if segment.sequence == from.segment {
                from.offset
            } else {
                0
            };
            match self.replay(segment, from, read) {
                // Deleted since the listing
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                replayed => replayed.map_err(|e| named(&segment.path, e))?,
            }
            if matches!(read, Progress::Reading { .. }) {
                break;
            }
        }
        Ok(())
    }

    fn replay(&mut self, segment: &Segment, from: u64, read: Progress) -> io::Result<()> {
        let file = File::open(&segment.path)?;
        let size = file.metadata()?.len();
        let mut head = vec![0; size.min(PREAMBLE_SIZE) as usize];
        file.read_exact_at(&mut head, 0)?;
        // Normal reading says what is wrong with it
        let Ok(preamble) = Preamble::parse(&head) else {
            return Ok(());
        };
        // A checkpoint in a batch is the batch's offset: the entries of it that were read are told by
        // their sequence
        let until = match read {
            Progress::Reading { next_sequence, .. } => Some(next_sequence),
            _ => None,
        };
        let limit = match preamble.seal {
            Some(seal) if (PREAMBLE_SIZE..=size).contains(&seal.data_end) => seal.data_end,
            _ => size,
        };
        let source = ReadAhead::new(&file, size);
        let fragments = Fragments::new(&source, limit, preamble.block_size, preamble.codec);
        let stop = &self.stop;
        let pass = Pass {
            segment: &segment.name,
            from,
            // The whole of the first batch: a checkpoint from before version 1 may name an
            // exchange in it that is not the first
            expected: None,
            until,
            // As when it was first read: in a sealed segment, past any damage
            active: segment.is_active(&preamble),
            interrupted: &|| stop.is_stopped(),
        };
        let passed = pass::read(
            &fragments,
            &pass,
            &mut Silent,
            &mut InSegment::of(&mut self.reassembler, segment),
        );
        passed.failure.map_or(Ok(()), Err)
    }

    /// Waits until a shard has committed something since the last tick began, but no longer than
    /// `timeout`. Says whether one did; after a stop, never.
    ///
    /// Under load it never sleeps, and idle it reads a few counters a millisecond. A shard without a
    /// counter is only looked at every `timeout`.
    pub fn wait_for_news(&self, timeout: Duration) -> bool {
        if self.signals.is_empty() {
            self.stop.sleep(timeout);
            return false;
        }
        let start = Instant::now();
        let mut park = FIRST_PARK;
        loop {
            // First: a busy writer always has news
            if self.stop.is_stopped() {
                return false;
            }
            let news = self
                .signals
                .values()
                .map(read_signal)
                .ne(self.signals_seen.iter().copied());
            if news {
                return true;
            }
            let waited = start.elapsed();
            if waited >= timeout {
                return false;
            }
            if waited < SPIN {
                std::hint::spin_loop();
                continue;
            }
            self.stop.sleep(park.min(timeout - waited));
            park = (park * 2).min(LONGEST_PARK);
        }
    }

    fn watch_signals(&mut self, found: Vec<PathBuf>) {
        let mut signals = BTreeMap::new();
        let mut new = false;
        for path in found {
            let file = self.signals.remove(&path).or_else(|| {
                new = true;
                let file = File::open(&path).ok()?;
                let mut magic = [0; 4];
                file.read_exact_at(&mut magic, 0).ok()?;
                (u32::from_be_bytes(magic) == SIGNAL_MAGIC).then_some(file)
            });
            if let Some(file) = file {
                signals.insert(path, file);
            }
        }
        if new || !self.signals.is_empty() {
            // Something may have been committed after this tick read there: the next wait returns at
            // once, which costs a tick at most
            self.signals_seen = vec![None; signals.len()];
        }
        self.signals = signals;
    }

    fn load(&mut self) -> io::Result<()> {
        let bytes = match std::fs::read(&self.checkpoint_file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            // Not taken for none: everything would be delivered again
            Err(e) => return Err(named(&self.checkpoint_file, e)),
        };
        let read = Checkpoints::parse(&bytes)
            .map_err(|e| named(&self.checkpoint_file, io::Error::new(io::ErrorKind::InvalidData, e)))?;
        self.unplaced = read.unplaced;
        for (shard, of_shard) in read.shards {
            let segments = of_shard.segments.into_iter();
            self.checkpoints
                .extend(segments.map(|(sequence, read)| ((shard, sequence), read)));
            if let Some(open) = of_shard.open {
                let from = Start {
                    segment: open.segment,
                    offset: open.offset,
                    sequence: open.sequence,
                };
                let request_ids = open.request_ids.into_iter().collect();
                self.owed.insert(shard, Resume { from, request_ids });
            }
        }
        self.saved = self.checkpoints.clone();
        self.saved_open = self.owed.clone();
        self.saved_unplaced = self.unplaced.clone();
        self.saved_at = Some(Instant::now());
        let open: usize = self.owed.values().map(|r| r.request_ids.len()).sum();
        tracing::info!(
            "Carrying on from {} checkpoint(s) in {}, with {open} exchange(s) open",
            self.checkpoints.len(),
            self.checkpoint_file.display()
        );
        Ok(())
    }

    /// A segment appeared or went, or was finished or set aside: what retention and a restart act on.
    fn segment_state_changed(&self) -> bool {
        self.checkpoints.len() != self.saved.len()
            || self.unplaced != self.saved_unplaced
            || self.checkpoints.iter().any(|(key, now)| {
                let saved = self.saved.get(key);
                saved.is_none_or(|saved| std::mem::discriminant(saved) != std::mem::discriminant(now))
            })
    }

    /// Whether what is on disk is what has been read.
    fn save(&mut self) -> bool {
        let mut open = self.owed.clone();
        open.extend(self.reassembler.resume_points());
        if self.checkpoints == self.saved && open == self.saved_open && self.unplaced == self.saved_unplaced {
            return true;
        }
        // The outputs first: what a checkpoint covers is never read again, so it must not be on disk
        // before what was made of it
        let written = self
            .reassembler
            .listener_mut()
            .sync()
            .and_then(|()| self.write_checkpoints(&open));
        match written {
            Ok(()) => {
                self.saved = self.checkpoints.clone();
                self.saved_open = open;
                self.saved_unplaced = self.unplaced.clone();
                self.saved_at = Some(Instant::now());
                true
            }
            Err(e) => {
                tracing::error!("Could not save {}: {e}", self.checkpoint_file.display());
                false
            }
        }
    }

    fn write_checkpoints(&self, open: &BTreeMap<i32, Resume>) -> io::Result<()> {
        if self.checkpoints.is_empty() && open.is_empty() && self.unplaced.is_empty() {
            // Left behind, it would be applied to a new segment that gets an old one's number
            return match std::fs::remove_file(&self.checkpoint_file) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            };
        }
        let mut written = Checkpoints::default();
        written.unplaced = self.unplaced.clone();
        for (&(shard, sequence), &read) in &self.checkpoints {
            let shard = written.shards.entry(shard).or_default();
            shard.segments.insert(sequence, read);
        }
        for (&shard, Resume { from, request_ids }) in open {
            written.shards.entry(shard).or_default().open = Some(Open {
                segment: from.segment,
                offset: from.offset,
                sequence: from.sequence,
                request_ids: request_ids.iter().cloned().collect(),
            });
        }
        let temporary = self.checkpoint_file.with_extension("tmp");
        let mut file = File::create(&temporary)?;
        file.write_all(&written.to_json())?;
        // On disk before the rename and the rename after it: the gateway deletes by what this says
        file.sync_all()?;
        std::fs::rename(&temporary, &self.checkpoint_file)?;
        if let Some(dir) = self.checkpoint_file.parent() {
            File::open(dir)?.sync_all()?;
        }
        Ok(())
    }
}

/// Hands events to the reassembler, saying which segment they are from.
struct InSegment<'a, L> {
    reassembler: &'a mut Reassembler<L>,
    shard: i32,
    segment: i64,
}

impl<'a, L> InSegment<'a, L> {
    fn of(reassembler: &'a mut Reassembler<L>, segment: &Segment) -> InSegment<'a, L> {
        InSegment {
            reassembler,
            shard: segment.shard,
            segment: segment.sequence,
        }
    }
}

impl<L: ExchangeListener> EventSink for InSegment<'_, L> {
    fn event(
        &mut self,
        integrity: &mut dyn Integrity,
        offset: u64,
        sequence: i64,
        event: Event<'_>,
    ) -> Result<(), Refusal> {
        let start = Start {
            segment: self.segment,
            offset,
            sequence,
        };
        let shard = self.shard;
        self.reassembler.event(integrity, Origin { shard, start }, event)
    }
}

fn has_seal_magic(file: &File) -> bool {
    let mut magic = [0; 4];
    file.read_exact_at(&mut magic, format::OFF_SEAL_MAGIC).is_ok() && u32::from_be_bytes(magic) == format::SEAL_MAGIC
}

fn read_signal(file: &File) -> Option<u64> {
    let mut count = [0; 8];
    file.read_exact_at(&mut count, 8).ok()?;
    Some(u64::from_be_bytes(count))
}

fn named(path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}
