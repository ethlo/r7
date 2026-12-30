//! A journal shard: one active segment, rotated when full, written either entry by entry
//! (`compression: none`) or in zstd batches by a writer thread (`compression: zstd`,
//! design/journal-storage.md §4.0).

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll, Waker};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::format::{
    self, BATCH_HEADER_SIZE, CODEC_NONE, CODEC_ZSTD_BATCH, DEFAULT_BLOCK_SIZE, ENTRY_HEADER_SIZE, PREAMBLE_SIZE,
};
use crate::segment::{CommitSignal, Provider, Segment, Warmed};

/// Plain bytes a stage holds before it is compressed and placed as one batch.
pub const STAGE_SIZE: usize = 32 * 1024;
/// Largest body entry a compressed journal writes: half a stage, less room for the entry's own
/// framing and request id, so a piece always fits a stage beside the small entries around it.
pub const BODY_PIECE: usize = STAGE_SIZE / 2 - 512;
/// Stages that may wait for the writer before [`Shard::poll_ready`] holds writers back.
pub const BACKLOG: usize = 2;
/// How long an entry waits in a stage that is not full before the writer places it anyway.
pub const FLUSH_INTERVAL: Duration = Duration::from_millis(10);
/// How long closing waits for the writer thread to place what is staged.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

pub const MIN_COMPRESSION_LEVEL: i32 = 1;
pub const MAX_COMPRESSION_LEVEL: i32 = 19;

/// How a shard is set up.
#[derive(Debug, Clone)]
pub struct ShardConfig {
    pub dir: PathBuf,
    pub shard: u32,
    pub segment_size: u64,
    pub pre_fault: bool,
    /// zstd level from 1 to 19, or 0 to write entries uncompressed.
    pub compression_level: i32,
}

#[derive(Debug)]
pub enum JournalError {
    Closed,
    /// The shard stopped: its writer could not place a batch. Every later entry is refused.
    Failed(Arc<str>),
    /// No segment could ever hold the entry.
    TooLarge(u64),
    Io(io::Error),
}

impl fmt::Display for JournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => f.write_str("journal is closed"),
            Self::Failed(cause) => write!(f, "journal shard has failed: {cause}"),
            Self::TooLarge(n) => write!(f, "entry of {n} bytes can never fit a segment"),
            Self::Io(e) => write!(f, "journal write failed: {e}"),
        }
    }
}

impl std::error::Error for JournalError {}

impl From<io::Error> for JournalError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

fn require_fits_a_segment(content: u64, segment_size: u64) -> Result<(), JournalError> {
    let block = u64::from(DEFAULT_BLOCK_SIZE);
    if format::entry_end(format::entry_start(PREAMBLE_SIZE, block), content, block) > segment_size {
        return Err(JournalError::TooLarge(content));
    }
    Ok(())
}

/// The segment side of a shard: whoever holds it places records.
struct Writer {
    segment: Option<Segment>,
    warmer: Warmer,
    signal: CommitSignal,
    segment_size: u64,
    codec: u16,
    compressor: Option<zstd::bulk::Compressor<'static>>,
    packed: Vec<u8>,
    closed: bool,
    /// Set by the first write or seal that failed: the segment's state on disk is then
    /// unknown, so nothing more is placed in this shard (a retry at the same position could
    /// leave a failed write's bytes past a shorter record, readable as framing).
    failed: Option<Arc<str>>,
}

impl Writer {
    /// Passes the result on, stopping the shard if it is an I/O error.
    fn stop_on_error<T>(&mut self, result: Result<T, JournalError>) -> Result<T, JournalError> {
        if let Err(JournalError::Io(e)) = &result {
            tracing::error!("journal shard stopped: {e}");
            self.failed = Some(Arc::from(e.to_string()));
        }
        result
    }

    /// Rotates when `content` bytes do not fit the rest of the active segment.
    fn ensure_capacity(&mut self, content: u64) -> Result<&mut Segment, JournalError> {
        if self.closed {
            return Err(JournalError::Closed);
        }
        if let Some(cause) = &self.failed {
            return Err(JournalError::Failed(cause.clone()));
        }
        require_fits_a_segment(content, self.segment_size)?;
        let ready = self.ready(content);
        self.stop_on_error(ready)?;
        Ok(self.segment.as_mut().expect("just ensured"))
    }

    fn ready(&mut self, content: u64) -> Result<(), JournalError> {
        if self.segment.as_ref().is_some_and(|s| !s.fits(content)) {
            // A segment whose seal failed stays unsealed and the shard stops: recovery at the
            // next start seals it from what it holds
            if let Some(retiring) = self.segment.take() {
                retiring.seal(false)?;
            }
        }
        if self.segment.is_none() {
            let warmed = self.warmer.take()?;
            self.segment = Some(Segment::start(
                warmed,
                self.segment_size,
                DEFAULT_BLOCK_SIZE,
                self.codec,
            )?);
            self.signal.signal();
        }
        Ok(())
    }

    /// Stamps the Sequence of one uncompressed entry, still zero, and places it.
    fn place_entry(&mut self, content: &mut [u8]) -> Result<u64, JournalError> {
        let segment = self.ensure_capacity(content.len() as u64)?;
        content[..4].copy_from_slice(&segment.next_sequence().to_be_bytes());
        let placed = segment.place(content, 1).map_err(JournalError::from);
        let taken = self.stop_on_error(placed)?;
        self.signal.signal();
        Ok(taken)
    }

    /// Compresses `plain` (`count` entries whose Sequences sit at `offsets`) as one batch and
    /// places it. The Sequences are stamped here, once the segment it lands in is known.
    fn place_batch(&mut self, plain: &mut [u8], offsets: &[usize]) -> Result<u64, JournalError> {
        let bound = BATCH_HEADER_SIZE + format::compress_bound(plain.len());
        let level = self.compression_level();
        let segment = self.ensure_capacity(bound as u64)?;
        let first = segment.next_sequence();
        for (i, &at) in offsets.iter().enumerate() {
            plain[at..at + 4].copy_from_slice(&first.wrapping_add(i as u32).to_be_bytes());
        }
        let compressor = match &mut self.compressor {
            Some(c) => c,
            None => self.compressor.insert(zstd::bulk::Compressor::new(level)?),
        };
        self.packed.clear();
        self.packed.reserve(bound);
        self.packed.extend_from_slice(&(plain.len() as u32).to_be_bytes());
        self.packed.extend_from_slice(&(offsets.len() as u32).to_be_bytes());
        let frame = compressor.compress(plain)?;
        self.packed.extend_from_slice(&frame);
        let segment = self.segment.as_mut().expect("ensured above");
        let placed = segment
            .place(&self.packed, offsets.len() as u32)
            .map_err(JournalError::from);
        let taken = self.stop_on_error(placed)?;
        self.signal.signal();
        Ok(taken)
    }

    fn compression_level(&self) -> i32 {
        self.warmer.compression_level
    }

    fn close(&mut self) -> io::Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let sealed = match self.segment.take() {
            Some(segment) => segment.seal(true).map(|_| ()),
            None => Ok(()),
        };
        self.signal.signal();
        self.warmer.stop();
        sealed
    }
}

/// Creates the next segment file ahead of need on its own thread, so a rotation does not wait
/// for the sequence marker's fsync.
struct Warmer {
    next: Option<Receiver<io::Result<Warmed>>>,
    thread: Option<JoinHandle<()>>,
    stop: Option<SyncSender<()>>,
    compression_level: i32,
}

impl Warmer {
    fn start(mut provider: Provider, shard: u32, compression_level: i32) -> io::Result<Warmer> {
        let (tx, rx) = sync_channel::<io::Result<Warmed>>(0);
        let (stop_tx, stop_rx) = sync_channel::<()>(1);
        let thread = std::thread::Builder::new()
            .name(format!("r7-warmer-shard-{shard}"))
            .spawn(move || {
                loop {
                    let mut warmed = provider.create();
                    let started = warmed.as_mut().ok().map(Warmed::until_started);
                    if let Err(unsent) = tx.send(warmed) {
                        if let Ok(w) = unsent.0 {
                            w.discard();
                        }
                        return;
                    }
                    let Some(started) = started else { return };
                    // The next file is there only once this one has a preamble: recovery takes a
                    // file without one, and with a file after it, for one a power loss emptied
                    let _ = started.recv();
                    if stop_rx.try_recv().is_ok() {
                        return;
                    }
                }
            })?;
        Ok(Warmer {
            next: Some(rx),
            thread: Some(thread),
            stop: Some(stop_tx),
            compression_level,
        })
    }

    fn take(&mut self) -> io::Result<Warmed> {
        let started = Instant::now();
        let next = self
            .next
            .as_ref()
            .ok_or_else(|| io::Error::other("segment warmer stopped"))?;
        let warmed = next.recv().map_err(|_| io::Error::other("segment warmer stopped"))??;
        let waited = started.elapsed();
        if waited >= Duration::from_millis(100) {
            tracing::warn!(
                "Waited {} ms for a warmed segment; journal writes were blocked for that long",
                waited.as_millis()
            );
        }
        Ok(warmed)
    }

    fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.try_send(());
        }
        // Dropping the receiver ends the thread at its next send, which discards that file
        drop(self.next.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Warmer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Entries staged for one batch.
struct Stage {
    plain: Vec<u8>,
    offsets: Vec<usize>,
    first_staged: Instant,
}

impl Stage {
    fn new() -> Stage {
        Stage {
            plain: Vec::with_capacity(STAGE_SIZE),
            offsets: Vec::new(),
            first_staged: Instant::now(),
        }
    }

    fn count(&self) -> usize {
        self.offsets.len()
    }

    fn add(&mut self, fb: &[u8], raw: &[u8]) {
        self.offsets.push(self.plain.len());
        push_entry(&mut self.plain, fb, raw);
    }

    fn clear(&mut self) {
        self.plain.clear();
        self.offsets.clear();
    }
}

/// An entry's content with its Sequence left zero: Sequence, FBLen, RawLen, FlatBuffer, raw.
fn push_entry(out: &mut Vec<u8>, fb: &[u8], raw: &[u8]) {
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(fb.len() as u32).to_be_bytes());
    out.extend_from_slice(&(raw.len() as u32).to_be_bytes());
    out.extend_from_slice(fb);
    out.extend_from_slice(raw);
}

/// Entries on their way to the writer thread. Adding one never waits, so a thread that serves
/// many exchanges is not held up by a slow disk; [`Shard::poll_ready`] is what bounds them.
struct Batching {
    filling: Stage,
    /// Full stages, oldest first.
    waiting: VecDeque<Stage>,
    /// Emptied stages, to fill again.
    spare: Vec<Stage>,
    /// Whether the writer has a stage out.
    placing: bool,
    placed: u64,
    flush_requested: u64,
    stopping: bool,
    failure: Option<Arc<str>>,
    flush_interval: Duration,
    /// Whom to wake once the writer catches up, by the number its [`Waiting`] has.
    held_back: HashMap<u64, Waker>,
    last_waiting: u64,
}

impl Batching {
    /// Moves what is being filled to the end of the queue.
    fn queue_filling(&mut self) {
        if self.filling.count() > 0 {
            let fresh = self.spare.pop().unwrap_or_else(Stage::new);
            self.waiting.push_back(std::mem::replace(&mut self.filling, fresh));
        }
    }

    /// Stages not placed yet, among them the one being filled.
    fn outstanding(&self) -> u64 {
        self.waiting.len() as u64 + u64::from(self.placing) + u64::from(self.filling.count() > 0)
    }

    /// Whom to wake with [`wake`] once the lock is let go: waking one can drop another's
    /// [`Waiting`], which takes it.
    #[must_use]
    fn let_go(&mut self) -> HashMap<u64, Waker> {
        std::mem::take(&mut self.held_back)
    }
}

fn wake(held_back: HashMap<u64, Waker>) {
    held_back.into_values().for_each(Waker::wake);
}

/// Whoever asks [`Shard::poll_ready`], from one asking to the next. Dropped, it is not waited for
/// any more: a client that gives up while the disk hangs leaves nothing behind.
#[derive(Default)]
pub struct Waiting(Option<(Weak<Inner>, u64)>);

impl Drop for Waiting {
    fn drop(&mut self) {
        let Some((shard, number)) = self.0.take() else { return };
        if let Some(batcher) = shard.upgrade().as_ref().and_then(|inner| inner.batcher.as_ref()) {
            let waker = lock(&batcher.state).held_back.remove(&number);
            drop(waker);
        }
    }
}

struct Batcher {
    state: Mutex<Batching>,
    work: Condvar,
    batch_placed: Condvar,
    writer_done: Mutex<bool>,
    writer_done_signal: Condvar,
}

struct Inner {
    shard: u32,
    writer: Mutex<Writer>,
    batcher: Option<Batcher>,
    segment_size: u64,
    body_piece: usize,
    bytes_placed: AtomicU64,
}

/// One shard of the journal. Cheap to clone; every clone writes the same segments. Dropping the
/// last one closes the shard, as [`Shard::close`] does.
#[derive(Clone)]
pub struct Shard {
    inner: Arc<Owned>,
}

/// The handles' side of a shard. The writer thread holds [`Inner`] itself, so it does not keep
/// this alive.
struct Owned(Arc<Inner>);

impl std::ops::Deref for Owned {
    type Target = Inner;

    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if self.0.batcher.as_ref().is_some_and(|b| lock(&b.state).stopping) {
            // Closed already, or given up on
            return;
        }
        if let Err(e) = self.0.close() {
            tracing::error!("Journal shard {} could not be closed: {e}", self.0.shard);
        }
    }
}

impl Inner {
    fn close(&self) -> io::Result<()> {
        if let Some(batcher) = &self.batcher {
            let held_back = {
                let mut state = lock(&batcher.state);
                state.stopping = true;
                batcher.work.notify_all();
                batcher.batch_placed.notify_all();
                state.let_go()
            };
            wake(held_back);
            let done = lock(&batcher.writer_done);
            let (done, _) = batcher
                .writer_done_signal
                .wait_timeout_while(done, SHUTDOWN_TIMEOUT, |done| !*done)
                .unwrap_or_else(|p| p.into_inner());
            if !*done {
                tracing::warn!(
                    "Journal shard {}'s writer thread was still placing entries after {} ms; leaving the segment unsealed for recovery.",
                    self.shard,
                    SHUTDOWN_TIMEOUT.as_millis()
                );
                return Ok(());
            }
        }
        lock(&self.writer).close()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Shard {
    pub fn open(config: &ShardConfig) -> io::Result<Shard> {
        let level = config.compression_level;
        if level != 0 && !(MIN_COMPRESSION_LEVEL..=MAX_COMPRESSION_LEVEL).contains(&level) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "compression level must be 0 or from {MIN_COMPRESSION_LEVEL} to {MAX_COMPRESSION_LEVEL}, got {level}"
                ),
            ));
        }
        let provider = Provider::new(&config.dir, config.shard, config.segment_size, config.pre_fault)?;
        let segment_size = provider.segment_size();
        let writer = Writer {
            segment: None,
            warmer: Warmer::start(provider, config.shard, level)?,
            signal: CommitSignal::open(&config.dir, config.shard),
            segment_size,
            codec: if level > 0 { CODEC_ZSTD_BATCH } else { CODEC_NONE },
            compressor: None,
            packed: Vec::new(),
            closed: false,
            failed: None,
        };
        let batcher = (level > 0).then(|| Batcher {
            state: Mutex::new(Batching {
                filling: Stage::new(),
                waiting: VecDeque::new(),
                spare: Vec::new(),
                placing: false,
                placed: 0,
                flush_requested: 0,
                stopping: false,
                failure: None,
                flush_interval: FLUSH_INTERVAL,
                held_back: HashMap::new(),
                last_waiting: 0,
            }),
            work: Condvar::new(),
            batch_placed: Condvar::new(),
            // Until the thread starts
            writer_done: Mutex::new(true),
            writer_done_signal: Condvar::new(),
        });
        let inner = Owned(Arc::new(Inner {
            shard: config.shard,
            writer: Mutex::new(writer),
            batcher,
            segment_size,
            // Uncompressed, a large entry costs the other writers no more than the copy, so it is
            // only cut to fit a segment
            body_piece: if level > 0 {
                BODY_PIECE
            } else {
                usize::try_from(segment_size / 2).unwrap_or(usize::MAX)
            },
            bytes_placed: AtomicU64::new(0),
        }));
        // The writer starts the first segment now, as Java's does, so a journal that cannot
        // create one fails at startup rather than on the first request
        lock(&inner.writer).ensure_capacity(1).map_err(|e| match e {
            JournalError::Io(e) => e,
            other => io::Error::other(other.to_string()),
        })?;
        if inner.batcher.is_some() {
            let shard = Arc::clone(&inner.0);
            let done = |done| {
                if let Some(batcher) = &inner.batcher {
                    *lock(&batcher.writer_done) = done;
                }
            };
            done(false);
            std::thread::Builder::new()
                .name(format!("r7-journal-writer-{}", config.shard))
                .spawn(move || run_writer(&shard))
                .inspect_err(|_| done(true))?;
        }
        Ok(Shard { inner: Arc::new(inner) })
    }

    /// Whether entries are batched, so bodies must be cut into [`BODY_PIECE`]s.
    pub fn compressed(&self) -> bool {
        self.inner.batcher.is_some()
    }

    /// The largest body entry to write in one piece.
    pub fn body_piece(&self) -> usize {
        self.inner.body_piece
    }

    /// Bytes placed in segments, after compression.
    pub fn bytes_placed(&self) -> u64 {
        self.inner.bytes_placed.load(Ordering::Relaxed)
    }

    /// Why the shard stopped accepting entries, if it did.
    pub fn failure(&self) -> Option<Arc<str>> {
        match &self.inner.batcher {
            Some(batcher) => lock(&batcher.state).failure.clone(),
            None => lock(&self.inner.writer).failed.clone(),
        }
    }

    /// Appends one entry: a FlatBuffer `JournalEvent` and its raw payload. Returns the entry's
    /// plain content length. With compression the entry is staged, readable once its batch is
    /// placed; without it, committed when this returns.
    pub fn append(&self, fb: &[u8], raw: &[u8]) -> Result<usize, JournalError> {
        let length = ENTRY_HEADER_SIZE + fb.len() + raw.len();
        let Some(batcher) = &self.inner.batcher else {
            let mut content = Vec::with_capacity(length);
            push_entry(&mut content, fb, raw);
            let taken = lock(&self.inner.writer).place_entry(&mut content)?;
            self.inner.bytes_placed.fetch_add(taken, Ordering::Relaxed);
            return Ok(length);
        };
        if length > STAGE_SIZE {
            let batch = BATCH_HEADER_SIZE + format::compress_bound(length);
            require_fits_a_segment(batch as u64, self.inner.segment_size)?;
        }
        let mut state = lock(&batcher.state);
        require_open(&state)?;
        // An entry larger than a stage is a batch of its own
        if state.filling.count() > 0 && STAGE_SIZE.saturating_sub(state.filling.plain.len()) < length {
            state.queue_filling();
            batcher.work.notify_one();
        }
        if state.filling.count() == 0 {
            state.filling.first_staged = Instant::now();
            batcher.work.notify_one();
        }
        state.filling.add(fb, raw);
        Ok(length)
    }

    /// Ready when the writer keeps up, or when the shard has stopped and will say so itself. An
    /// exchange waits for this before it adds what it can wait with: its first record and each
    /// piece of a body. The records that end it are added regardless.
    pub fn poll_ready(&self, cx: &mut Context<'_>, waiting: &mut Waiting) -> Poll<()> {
        let Some(batcher) = &self.inner.batcher else {
            return Poll::Ready(());
        };
        let mut state = lock(&batcher.state);
        if state.waiting.len() < BACKLOG || require_open(&state).is_err() {
            return Poll::Ready(());
        }
        let (_, number) = waiting.0.get_or_insert_with(|| {
            state.last_waiting += 1;
            (Arc::downgrade(&self.inner.0), state.last_waiting)
        });
        state.held_back.insert(*number, cx.waker().clone());
        Poll::Pending
    }

    /// Places everything staged before this call.
    pub fn flush(&self) -> Result<(), JournalError> {
        let Some(batcher) = &self.inner.batcher else {
            return Ok(());
        };
        let mut state = lock(&batcher.state);
        require_open(&state)?;
        let target = state.placed + state.outstanding();
        state.flush_requested = state.flush_requested.max(target);
        batcher.work.notify_one();
        while state.placed < target {
            require_open(&state)?;
            state = batcher.batch_placed.wait(state).unwrap_or_else(|p| p.into_inner());
        }
        Ok(())
    }

    /// For tests that assert how entries are batched: stages are then placed only when full,
    /// flushed or closed.
    pub fn hold_batches_until_full(&self) {
        if let Some(batcher) = &self.inner.batcher {
            lock(&batcher.state).flush_interval = Duration::from_secs(1 << 30);
        }
    }

    /// For tests: a disk that takes nothing until what this returns is dropped.
    pub fn stall(&self) -> impl Drop + '_ {
        lock(&self.inner.writer)
    }

    /// Stages waiting for the writer, for tests.
    pub fn backlog(&self) -> usize {
        let batcher = self.inner.batcher.as_ref();
        batcher.map_or(0, |b| lock(&b.state).waiting.len())
    }

    /// Places what is staged, seals the active segment and stops. Later entries are refused.
    pub fn close(&self) -> io::Result<()> {
        self.inner.close()
    }

    /// The active segment's path and write position, for tests.
    pub fn active(&self) -> Option<(PathBuf, u64)> {
        lock(&self.inner.writer)
            .segment
            .as_ref()
            .map(|s| (s.path().to_path_buf(), s.position()))
    }
}

fn require_open(state: &Batching) -> Result<(), JournalError> {
    if let Some(failure) = &state.failure {
        return Err(JournalError::Failed(failure.clone()));
    }
    if state.stopping {
        return Err(JournalError::Closed);
    }
    Ok(())
}

fn fail(state: &mut Batching, batcher: &Batcher, shard: u32, cause: &str, lost: usize) {
    state.failure = Some(Arc::from(cause));
    state.filling.clear();
    state.waiting.clear();
    tracing::error!(
        "Journal shard {shard} stopped: {cause}. {lost} staged entr{} could not be placed and {} lost; the shard refuses entries from now on.",
        if lost == 1 { "y" } else { "ies" },
        if lost == 1 { "is" } else { "are" }
    );
    batcher.work.notify_all();
    batcher.batch_placed.notify_all();
}

/// The writer thread of a compressed shard: takes stages in turn, the one being filled when it
/// is flushed, past the flush interval or the shard is stopping, and places each as one batch.
fn run_writer(inner: &Inner) {
    let batcher = inner.batcher.as_ref().expect("a compressed shard");
    let mut state = lock(&batcher.state);
    while state.failure.is_none() {
        let due = state.stopping
            || state.placed < state.flush_requested
            || state.filling.first_staged.elapsed() >= state.flush_interval;
        if state.waiting.is_empty() && due {
            state.queue_filling();
        }
        if let Some(mut stage) = state.waiting.pop_front() {
            state.placing = true;
            let caught_up = state.waiting.len() < BACKLOG;
            let held_back = if caught_up { state.let_go() } else { HashMap::new() };
            drop(state);
            wake(held_back);
            let placed = lock(&inner.writer).place_batch(&mut stage.plain, &stage.offsets);
            state = lock(&batcher.state);
            state.placing = false;
            match placed {
                Ok(taken) => {
                    inner.bytes_placed.fetch_add(taken, Ordering::Relaxed);
                    stage.clear();
                    if state.spare.len() <= BACKLOG && stage.plain.capacity() == STAGE_SIZE {
                        state.spare.push(stage);
                    }
                    state.placed += 1;
                    batcher.batch_placed.notify_all();
                }
                Err(e) => {
                    let staged = state.waiting.iter().map(Stage::count).sum::<usize>();
                    let lost = stage.count() + staged + state.filling.count();
                    fail(&mut state, batcher, inner.shard, &e.to_string(), lost);
                    break;
                }
            }
        } else if state.stopping {
            break;
        } else if state.filling.count() == 0 {
            state = batcher.work.wait(state).unwrap_or_else(|p| p.into_inner());
        } else {
            let left = state
                .flush_interval
                .saturating_sub(state.filling.first_staged.elapsed());
            state = batcher
                .work
                .wait_timeout(state, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }
    let held_back = state.let_go();
    drop(state);
    wake(held_back);
    *lock(&batcher.writer_done) = true;
    batcher.writer_done_signal.notify_all();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn wait_until(what: &str, mut met: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !met() {
            assert!(Instant::now() < deadline, "{what}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// While a disk hangs, an append still returns at once, whatever its size, and it is
    /// `poll_ready` that holds back; what was added is then placed in order.
    #[test]
    fn a_segment_file_is_created_only_once_the_one_before_it_has_a_preamble() {
        let dir = std::env::temp_dir().join(format!("r7-journal-warmer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("created");
        let files = || {
            crate::files_ending_in(&dir, crate::format::ACTIVE_EXTENSION)
                .expect("listed")
                .len()
        };
        let provider = Provider::new(&dir, 0, 1 << 20, false).expect("a provider");
        let mut warmer = Warmer::start(provider, 0, 0).expect("started");
        let warmed = warmer.take().expect("warmed");
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(files(), 1);
        let _segment = Segment::start(warmed, 1 << 20, DEFAULT_BLOCK_SIZE, 0).expect("started");
        wait_until("the next file", || files() == 2);
        drop(warmer);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_slow_disk_holds_back_who_asks_and_blocks_nobody() {
        let dir = std::env::temp_dir().join(format!("r7-journal-slow-disk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        crate::segment::create_directories(&dir).expect("temp dir");
        let shard = Shard::open(&ShardConfig {
            dir: dir.clone(),
            shard: 0,
            segment_size: 1024 * 1024,
            pre_fault: false,
            compression_level: 1,
        })
        .expect("shard opens");
        let woken = Arc::new(Woken::default());
        let waker = Waker::from(woken.clone());
        let mut cx = Context::from_waker(&waker);
        // As while the writer thread waits for the disk
        let disk = lock(&shard.inner.writer);
        let mut added = Vec::new();
        let mut add = |first: u8, length: usize| {
            shard.append(&vec![first; length], b"").expect("staged");
            added.push(first);
        };
        add(b'f', STAGE_SIZE + 1);
        let state = || lock(&shard.inner.batcher.as_ref().expect("compressed").state);
        wait_until("the writer has a stage out", || state().placing);
        let mut waiting = Waiting::default();
        while shard.poll_ready(&mut cx, &mut waiting).is_ready() {
            add(b's', STAGE_SIZE / 2);
            assert!(state().waiting.len() <= BACKLOG, "never held back");
        }
        assert!(shard.poll_ready(&mut cx, &mut waiting).is_pending());
        let mut gives_up = Waiting::default();
        assert!(shard.poll_ready(&mut cx, &mut gives_up).is_pending());
        assert_eq!(state().held_back.len(), 2, "each once, however often it asks");
        drop(gives_up);
        assert_eq!(state().held_back.len(), 1, "who gives up is forgotten");
        add(b'l', STAGE_SIZE + 1);
        add(b'e', 10);
        assert!(!woken.0.load(Ordering::Relaxed));
        drop(disk);
        wait_until("woken once the disk goes on", || woken.0.load(Ordering::Relaxed));
        assert!(shard.poll_ready(&mut cx, &mut waiting).is_ready());
        shard.close().expect("closed");

        let placed: Vec<u8> = crate::sealed_segments(&dir)
            .expect("listed")
            .iter()
            .flat_map(|s| crate::read_segment(s).expect("readable").records)
            .flat_map(|r| r.entries.iter().map(|e| e.fb[0]).collect::<Vec<_>>())
            .collect();
        assert_eq!(placed, added);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[derive(Default)]
    struct Woken(std::sync::atomic::AtomicBool);

    impl std::task::Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
}
