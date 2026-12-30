//! Segment files: creating, placing records in, sealing and naming them, and the per-shard
//! files beside them (`shard-<id>.seq`, `shard-<id>.ctl`).
//!
//! Records are written with positioned writes into the page cache rather than through a
//! mapping. The format fixes the bytes and the order they become visible in (§5.1), not how
//! they get there: a record is written whole except its commit magic, and the magic goes in
//! with a second write once the first has returned. A tailer mapping the file sees the same
//! page cache. What this buys over a mapping is that a full disk is an error from a write,
//! where a mapping would take the process down with `SIGBUS`, and no `unsafe` code.

use std::collections::hash_map::RandomState;
use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{Ordering, fence};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::format::{
    self, ACTIVE_EXTENSION, FIRST, FRAGMENT_HEADER_SIZE, FRAGMENT_MAGIC, FULL, LAST, MIDDLE, PREAMBLE_SIZE, Preamble,
    SEAL_MAGIC, SEALED_EXTENSION, Seal,
};

/// Mode of segment and bookkeeping files: owner read-write, group read, so a tailer running as
/// another user in the gateway's group can read them.
pub const FILE_MODE: u32 = 0o640;
/// Mode of a journal directory r7 creates.
pub const DIRECTORY_MODE: u32 = 0o750;

/// Smallest segment the gateway accepts.
pub const MIN_SEGMENT_SIZE: u64 = 64 * 1024;
/// Segments are whole blocks of the gateway's block size.
pub const SEGMENT_SIZE_MULTIPLE: u64 = format::DEFAULT_BLOCK_SIZE as u64;
/// Largest segment: the most whole blocks below 2 GiB, as the Java writer.
pub const MAX_SEGMENT_SIZE: u64 = (i32::MAX as u64) / SEGMENT_SIZE_MULTIPLE * SEGMENT_SIZE_MULTIPLE;

pub fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Creates `dir` and its parents with [`DIRECTORY_MODE`]; an existing directory keeps its mode.
pub fn create_directories(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(DIRECTORY_MODE).create(dir)
}

fn open_new(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(FILE_MODE)
        .open(path)
}

/// The active segment of a shard.
pub struct Segment {
    file: File,
    path: PathBuf,
    size: u64,
    block: u64,
    position: u64,
    next_sequence: u32,
    created_epoch_millis: i64,
    /// The record being written, from just after its commit magic: reused between records.
    image: Vec<u8>,
}

/// A segment file created ahead of need, its preamble not yet written.
pub struct Warmed {
    file: File,
    path: PathBuf,
    sequence: u64,
    /// Dropped with this, so that who holds the other end knows the preamble is written.
    taken: Option<Sender<()>>,
}

impl Segment {
    /// Takes a warmed file as the active segment, writing its preamble now.
    pub fn start(warmed: Warmed, size: u64, block_size: u32, codec: u16) -> io::Result<Segment> {
        let created = now_millis();
        let preamble = Preamble::encode(warmed.sequence, created, block_size, codec);
        if let Err(e) = warmed.file.write_all_at(&preamble, 0) {
            // It never held an entry: left behind, a lower-numbered file nobody writes to
            // would stand in front of every later segment of the shard
            let _ = std::fs::remove_file(&warmed.path);
            return Err(e);
        }
        drop(warmed.taken);
        Ok(Segment {
            file: warmed.file,
            path: warmed.path,
            size,
            block: u64::from(block_size),
            position: PREAMBLE_SIZE,
            next_sequence: format::FIRST_SEQUENCE,
            created_epoch_millis: created,
            image: Vec::new(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn position(&self) -> u64 {
        self.position
    }

    pub fn next_sequence(&self) -> u32 {
        self.next_sequence
    }

    /// Whether `content` bytes, with fragment headers and padding, fit the rest of the segment.
    pub fn fits(&self, content: u64) -> bool {
        format::entry_end(format::entry_start(self.position, self.block), content, self.block) <= self.size
    }

    /// Places one record (an entry's content, or a batch's) holding `entries` entries and
    /// commits it. The caller has checked [`fits`](Self::fits) and stamped the Sequences.
    /// Returns the bytes it took in the segment, padding included.
    pub fn place(&mut self, content: &[u8], entries: u32) -> io::Result<u64> {
        let block = self.block;
        let start = format::entry_start(self.position, block);
        let first = format::first_capacity(start, block).min(content.len() as u64) as usize;
        let image = &mut self.image;
        image.clear();
        // FULL or FIRST, from just after its magic. Everything after it in the file is
        // contiguous: a FIRST fragment ends at a boundary and every continuation fills its
        // block up to the LAST, so the whole record but one magic is a single write.
        let kind = if first == content.len() { FULL } else { FIRST };
        push_fragment(image, kind, &content[..first]);
        let mut at = first;
        while at < content.len() {
            let length = (format::continuation_capacity(block) as usize).min(content.len() - at);
            let kind = if at + length == content.len() { LAST } else { MIDDLE };
            image.extend_from_slice(&FRAGMENT_MAGIC.to_be_bytes());
            push_fragment(image, kind, &content[at..at + length]);
            at += length;
        }
        self.file.write_all_at(image, start + 4)?;
        // The commit (§5.1): nothing above may become visible after the magic does
        fence(Ordering::SeqCst);
        self.file.write_all_at(&FRAGMENT_MAGIC.to_be_bytes(), start)?;
        let end = start + 4 + image.len() as u64;
        let taken = end - self.position;
        self.position = end;
        self.next_sequence = self.next_sequence.wrapping_add(entries);
        Ok(taken)
    }

    /// Writes the seal record and renames the segment to its sealed name, or deletes it if it
    /// holds nothing. Returns the sealed path.
    pub fn seal(self, sync: bool) -> io::Result<Option<PathBuf>> {
        let last = self.next_sequence - 1;
        let seal = Seal {
            entry_count: u64::from(last),
            last_sequence: last,
            data_end: self.position,
            flags: 0,
        };
        stamp_seal(&self.file, &seal)?;
        if sync {
            self.file.sync_data()?;
        }
        drop(self.file);
        if self.position <= PREAMBLE_SIZE {
            fs::remove_file(&self.path)?;
            return Ok(None);
        }
        let name = self.path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let base = name.strip_suffix(ACTIVE_EXTENSION).unwrap_or(name);
        let target = self.path.with_file_name(format!(
            "{base}-{}-{}{SEALED_EXTENSION}",
            self.created_epoch_millis,
            now_millis()
        ));
        fs::rename(&self.path, &target)?;
        Ok(Some(target))
    }
}

/// A fragment from just after its magic: Type, Flags, Reserved, Length, CRC32C, Data.
fn push_fragment(image: &mut Vec<u8>, kind: u8, data: &[u8]) {
    let mut header = [0u8; FRAGMENT_HEADER_SIZE as usize];
    header[4] = kind;
    header[8..12].copy_from_slice(&(data.len() as u32).to_be_bytes());
    let crc = format::fragment_crc(&header, data);
    header[12..16].copy_from_slice(&crc.to_be_bytes());
    image.extend_from_slice(&header[4..]);
    image.extend_from_slice(data);
}

/// Writes a seal record: its fields first, the seal magic last (§3.2).
pub fn stamp_seal(file: &File, seal: &Seal) -> io::Result<()> {
    file.write_all_at(&format::seal_fields(seal), format::OFF_ENTRY_COUNT)?;
    fence(Ordering::SeqCst);
    file.write_all_at(&SEAL_MAGIC.to_be_bytes(), format::OFF_SEAL_MAGIC)
}

/// Creates a shard's segment files, numbering them from a counter that survives restarts and
/// retention deleting every segment (`shard-<id>.seq`).
pub struct Provider {
    dir: PathBuf,
    shard: u32,
    segment_size: u64,
    pre_fault: bool,
    sequence: u64,
}

impl Provider {
    pub fn new(dir: &Path, shard: u32, segment_size: u64, pre_fault: bool) -> io::Result<Provider> {
        if !(MIN_SEGMENT_SIZE..=MAX_SEGMENT_SIZE).contains(&segment_size)
            || !segment_size.is_multiple_of(SEGMENT_SIZE_MULTIPLE)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "segment size must be a multiple of {SEGMENT_SIZE_MULTIPLE} bytes from {MIN_SEGMENT_SIZE} to {MAX_SEGMENT_SIZE}, got {segment_size}"
                ),
            ));
        }
        let counted = read_persisted_sequence(&sequence_path(dir, shard))?;
        // With neither a counter nor segments, the directory is new, or it was emptied and a tailer
        // may still have its checkpoints: numbers from 1 on would then be those of segments it has
        // finished
        let sequence = highest_existing_sequence(dir, shard)?
            .max(counted)
            .unwrap_or_else(random_start);
        Ok(Provider {
            dir: dir.to_path_buf(),
            shard,
            segment_size,
            pre_fault,
            sequence,
        })
    }

    pub fn segment_size(&self) -> u64 {
        self.segment_size
    }

    /// The next segment file, full size and zero-filled, its number recorded first.
    pub fn create(&mut self) -> io::Result<Warmed> {
        let sequence = self.sequence + 1;
        persist_sequence(&self.dir, self.shard, sequence)?;
        self.sequence = sequence;
        let path = self.dir.join(format!(
            "shard-{}-{}-{sequence}{ACTIVE_EXTENSION}",
            self.shard,
            now_millis()
        ));
        let created = (|| {
            let file = open_new(&path)?;
            if self.pre_fault {
                // Blocks allocated up front: a full disk shows here, not halfway through
                rustix::fs::fallocate(&file, rustix::fs::FallocateFlags::empty(), 0, self.segment_size)?;
            } else {
                file.set_len(self.segment_size)?;
            }
            Ok(file)
        })();
        match created {
            Ok(file) => Ok(Warmed {
                file,
                path,
                sequence,
                taken: None,
            }),
            Err(e) => {
                let _ = fs::remove_file(&path);
                Err(e)
            }
        }
    }
}

impl Warmed {
    /// Until this file is a segment, or given up on.
    pub(crate) fn until_started(&mut self) -> Receiver<()> {
        let (tx, rx) = channel();
        self.taken = Some(tx);
        rx
    }

    /// Deletes a warmed file no writer took.
    pub fn discard(self) {
        drop(self.file);
        let _ = fs::remove_file(&self.path);
    }
}

/// Where a shard without a past starts to count: at random rather than from the clock, which may
/// have been set back since the directory was last used. Past what a shard that began at 1 has
/// counted to, and below 2^53, which JSON readers keep exact.
fn random_start() -> u64 {
    // std's hash keys come from the system's random source
    let random = RandomState::new().build_hasher().finish();
    (1 << 40) | (random >> 12)
}

fn sequence_path(dir: &Path, shard: u32) -> PathBuf {
    dir.join(format!("shard-{shard}.seq"))
}

/// The number in a segment name `shard-<id>-<millis>-<sequence>...`, or 0.
fn sequence_of(name: &str) -> u64 {
    let parts: Vec<&str> = name.split('-').collect();
    if parts.len() < 4 {
        return 0;
    }
    parts[3].split('.').next().and_then(|n| n.parse().ok()).unwrap_or(0)
}

/// The highest number among the shard's segments, if it has any.
fn highest_existing_sequence(dir: &Path, shard: u32) -> io::Result<Option<u64>> {
    if !dir.is_dir() {
        return Ok(None);
    }
    let prefix = format!("shard-{shard}-");
    let mut highest = None;
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        if let Some(name) = name.to_str().filter(|n| n.starts_with(&prefix)) {
            highest = highest.max(Some(sequence_of(name)).filter(|&number| number > 0));
        }
    }
    Ok(highest)
}

/// Sees to it that `shard` never numbers a segment `sequence` again, before the one that has the
/// number is deleted. Its counter says so already, unless it was lost or segments were restored
/// without it. The caller holds the directory for this process.
pub fn count(dir: &Path, shard: u32, sequence: u64) -> io::Result<()> {
    count_with(dir, shard, sequence, sync_directory)
}

fn count_with(dir: &Path, shard: u32, sequence: u64, sync: fn(&Path) -> io::Result<()>) -> io::Result<()> {
    if read_persisted_sequence(&sequence_path(dir, shard))? < Some(sequence) {
        write_sequence(dir, shard, sequence)?;
    }
    // Also of one that was high enough: it may be from a write whose own sync failed
    sync(dir)
}

/// The directory's entries, so that what was renamed into it survives a power loss.
fn sync_directory(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

fn read_persisted_sequence(path: &Path) -> io::Result<Option<u64>> {
    match fs::read_to_string(path) {
        Ok(text) => text.trim().parse().map(Some).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "cannot read segment sequence marker {}; refusing to start rather than risk reusing a segment key",
                    path.display()
                ),
            )
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn persist_sequence(dir: &Path, shard: u32, sequence: u64) -> io::Result<()> {
    write_sequence(dir, shard, sequence)?;
    sync_directory(dir)
}

fn write_sequence(dir: &Path, shard: u32, sequence: u64) -> io::Result<()> {
    let path = sequence_path(dir, shard);
    let tmp = dir.join(format!("shard-{shard}.seq.tmp"));
    let _ = fs::remove_file(&tmp);
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(FILE_MODE)
            .open(&tmp)?;
        file.write_all(sequence.to_string().as_bytes())?;
        file.sync_all()?;
        fs::rename(&tmp, &path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// `shard-<id>.ctl`: a counter bumped after every commit, so a tailer can tell a shard has news
/// without reading it. A hint only; never fsync'd or recovered.
pub struct CommitSignal {
    file: Option<File>,
    count: u64,
}

pub const SIGNAL_MAGIC: u32 = 0x5237_4353;
const SIGNAL_SIZE: u64 = 64;

impl CommitSignal {
    /// Takes over the shard's signal, carrying on from its count. Never fails: without it,
    /// tailers poll.
    pub fn open(dir: &Path, shard: u32) -> CommitSignal {
        let path = dir.join(format!("shard-{shard}.ctl"));
        let opened = (|| {
            let file = open_new(&path)?;
            if file.metadata()?.len() < SIGNAL_SIZE {
                file.set_len(SIGNAL_SIZE)?;
            }
            file.write_all_at(&SIGNAL_MAGIC.to_be_bytes(), 0)?;
            let mut count = [0u8; 8];
            file.read_exact_at(&mut count, 8)?;
            Ok::<_, io::Error>((file, u64::from_be_bytes(count)))
        })();
        match opened {
            Ok((file, count)) => CommitSignal {
                file: Some(file),
                count,
            },
            Err(e) => {
                tracing::warn!(
                    "Could not create commit signal {}; tailers will poll this shard: {e}",
                    path.display()
                );
                CommitSignal { file: None, count: 0 }
            }
        }
    }

    pub fn signal(&mut self) {
        if let Some(file) = &self.file {
            self.count += 1;
            let _ = file.write_all_at(&self.count.to_be_bytes(), 8);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_counts_only_once_the_directory_is_synced() {
        let dir = std::env::temp_dir().join(format!("r7-journal-count-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("a directory");
        let broken = |_: &Path| Err(io::Error::other("no sync"));
        // The first try writes the counter, and the second finds it written
        for _ in 0..2 {
            count_with(&dir, 0, 5, broken).expect_err("not synced");
            assert_eq!(read_persisted_sequence(&sequence_path(&dir, 0)).expect("read"), Some(5));
        }
        count(&dir, 0, 5).expect("synced");
        count(&dir, 0, 3).expect("synced");
        assert_eq!(read_persisted_sequence(&sequence_path(&dir, 0)).expect("read"), Some(5));
        let _ = fs::remove_dir_all(&dir);
    }
}
