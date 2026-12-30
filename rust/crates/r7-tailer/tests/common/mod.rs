//! What the tailer's tests share: a journal to read, and a consumer that keeps all it is told.
#![allow(dead_code)]

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use r7_journal::events::{Checksum, End, IpSource, Level};
use r7_journal::{Journal, JournalConfig};
use r7_tailer::exchange::{BodyKind, Exchange, ExchangeListener, Incomplete, Refusal};
use r7_tailer::integrity::Integrity;
use r7_tailer::reassembly::ReassemblyOptions;
use r7_tailer::tailer::{Stop, Tailer};
use serde_json::{Value, json};

pub const SEGMENT_SIZE: u64 = 8 * 32 * 1024;

/// An empty directory of the test's own, removed when it goes.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("r7-tailer-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a directory");
        TempDir(dir)
    }
}

impl std::ops::Deref for TempDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A journal of one shard in `dir`; `level` 0 writes it uncompressed. Its segments are numbered
/// from 1 where no tailer has been.
pub fn journal(dir: &Path, level: i32) -> Journal {
    let counter = dir.join("shard-0.seq");
    if !counter.exists() && !dir.join(r7_journal::progress::FILE_NAME).exists() {
        std::fs::write(counter, "0").expect("written");
    }
    Journal::open(&JournalConfig {
        dir: dir.to_path_buf(),
        shard_count: 1,
        segment_size: SEGMENT_SIZE,
        pre_fault: false,
        compression_level: level,
    })
    .expect("a journal")
}

pub fn request(journal: &Journal, id: &str) {
    let headers: Vec<(&str, &str)> = vec![("Host", "api.example.com")];
    journal
        .client_request(
            Level::Full,
            id,
            format!("GET /{id} HTTP/1.1").as_bytes(),
            &headers,
            &[127, 0, 0, 1],
            IpSource::Socket,
        )
        .expect("journaled");
}

pub fn body(journal: &Journal, id: &str, piece: &str) {
    journal.request_body(id, piece.as_bytes()).expect("journaled");
}

pub fn end(journal: &Journal, id: &str) {
    end_with(journal, id, Checksum::NotRecorded);
}

pub fn end_with(journal: &Journal, id: &str, request_checksum: Checksum) {
    let end = End {
        client_start: 1,
        client_end: 2,
        status: 200,
        request_checksum,
        ..End::default()
    };
    journal.end_exchange(id, &end).expect("journaled");
}

pub fn whole(journal: &Journal, id: &str) {
    request(journal, id);
    end(journal, id);
}

pub fn segments(dir: &Path, extension: &str) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("a directory")
        .map(|entry| entry.expect("an entry").path())
        .filter(|path| path.to_string_lossy().ends_with(extension))
        .collect();
    files.sort();
    files
}

#[derive(Default)]
pub struct Told {
    pub exchanges: Vec<Exchange>,
    /// Everything but whole exchanges and damage, as `expected-report.json` words it.
    pub incomplete: Vec<Value>,
    pub integrity: Vec<Value>,
    pub stalls: usize,
    /// Ids whose exchange is refused, and which callbacks refuse everything.
    pub refuse: Vec<String>,
    pub refuse_mismatches: bool,
    /// How many exchanges were taken when they were last put on disk, and whether that fails.
    pub synced: usize,
    pub refuse_sync: bool,
}

impl Told {
    pub fn delivered(&self) -> Vec<&str> {
        self.exchanges.iter().map(|e| e.request_id.as_str()).collect()
    }

    /// The events of one kind, by what is said of each under `field`.
    pub fn of(&self, event: &str, field: &str) -> Vec<Value> {
        self.incomplete
            .iter()
            .chain(&self.integrity)
            .filter(|e| e["event"] == event)
            .map(|e| e[field].clone())
            .collect()
    }
}

/// Both listeners, over what was told so far.
#[derive(Clone, Default)]
pub struct Collector(pub Rc<RefCell<Told>>);

impl ExchangeListener for Collector {
    fn complete(&mut self, exchange: &Exchange) -> Result<(), Refusal> {
        let mut told = self.0.borrow_mut();
        if told.refuse.contains(&exchange.request_id) {
            return Err("the consumer is unavailable".into());
        }
        told.exchanges.push(exchange.clone());
        Ok(())
    }

    fn incomplete_end(&mut self, exchange: &Exchange, reason: Incomplete) -> Result<(), Refusal> {
        let event = json!({"event": "incomplete_end", "request_id": exchange.request_id, "reason": reason.name()});
        self.0.borrow_mut().incomplete.push(event);
        Ok(())
    }

    fn abandoned(&mut self, exchange: &Exchange, reason: Incomplete) -> Result<(), Refusal> {
        let event = json!({"event": "abandoned", "request_id": exchange.request_id, "reason": reason.name()});
        self.0.borrow_mut().incomplete.push(event);
        Ok(())
    }

    fn orphaned_end(&mut self, request_id: &str) -> Result<(), Refusal> {
        let event = json!({"event": "orphaned_end", "request_id": request_id});
        self.0.borrow_mut().incomplete.push(event);
        Ok(())
    }

    fn orphaned_body(&mut self, request_id: &str, kind: BodyKind) -> Result<(), Refusal> {
        let event = json!({"event": "orphaned_body", "request_id": request_id, "kind": kind.name()});
        self.0.borrow_mut().incomplete.push(event);
        Ok(())
    }

    fn sync(&mut self) -> std::io::Result<()> {
        let mut told = self.0.borrow_mut();
        if told.refuse_sync {
            return Err(std::io::ErrorKind::StorageFull.into());
        }
        told.synced = told.exchanges.len();
        Ok(())
    }

    fn checksum_mismatch(
        &mut self,
        exchange: &Exchange,
        kind: BodyKind,
        journaled: Checksum,
        observed: Checksum,
    ) -> Result<(), Refusal> {
        let mut told = self.0.borrow_mut();
        if told.refuse_mismatches {
            return Err("the consumer is unavailable".into());
        }
        told.incomplete.push(json!({
            "event": "checksum_mismatch", "request_id": exchange.request_id, "kind": kind.name(),
            "journaled": journaled.to_string(), "observed": observed.to_string(),
        }));
        Ok(())
    }
}

impl Integrity for Collector {
    fn entries_missing(&mut self, segment: &str, offset: u64, expected: i64, found: i64) {
        self.0.borrow_mut().integrity.push(json!({
            "event": "entries_missing", "segment": segment, "offset": offset,
            "expected_sequence": expected, "found_sequence": found, "missing": found - expected,
        }));
    }

    fn corrupt_region(&mut self, segment: &str, offset: u64, bytes_skipped: u64, reason: &str) {
        self.0.borrow_mut().integrity.push(json!({
            "event": "corrupt_region", "segment": segment, "offset": offset,
            "bytes_skipped": bytes_skipped, "reason": reason,
        }));
    }

    fn sequence_regression(&mut self, segment: &str, offset: u64, expected: i64, found: i64) {
        self.0.borrow_mut().integrity.push(json!({
            "event": "sequence_regression", "segment": segment, "offset": offset,
            "expected_sequence": expected, "found_sequence": found,
        }));
    }

    fn delta_unreconstructable(&mut self, request_id: &str, part: &str, reason: &str) {
        self.0.borrow_mut().integrity.push(json!({
            "event": "delta_unreconstructable", "request_id": request_id, "part": part, "reason": reason,
        }));
    }

    fn segment_quarantined(&mut self, segment: &str, reason: &str) {
        let event = json!({"event": "segment_quarantined", "segment": segment, "reason": reason});
        self.0.borrow_mut().integrity.push(event);
    }

    fn delivery_stalled(&mut self, _segment: &str, _offset: u64, _sequence: i64, _cause: &Refusal) {
        self.0.borrow_mut().stalls += 1;
    }

    fn damaged_while_written(&mut self, segment: &str, offset: u64, problem: &str) {
        self.0.borrow_mut().integrity.push(json!({
            "event": "damaged_while_written", "segment": segment, "offset": offset, "reason": problem,
        }));
    }
}

pub fn options() -> ReassemblyOptions {
    ReassemblyOptions {
        max_age: Duration::from_secs(3600),
        ..ReassemblyOptions::default()
    }
}

/// A tailer over `dir` with its checkpoints beside the segments, and what it tells.
pub fn tailer(dir: &Path) -> (Tailer<Collector, Collector>, Rc<RefCell<Told>>) {
    tailer_with(dir, options(), Stop::default())
}

pub fn tailer_with(
    dir: &Path,
    options: ReassemblyOptions,
    stop: Stop,
) -> (Tailer<Collector, Collector>, Rc<RefCell<Told>>) {
    let collector = Collector::default();
    let told = collector.0.clone();
    let tailer = Tailer::open(dir, dir, collector.clone(), collector, options, stop).expect("a tailer");
    (tailer, told)
}

/// What one tick of a new tailer over `dir` tells: a run that is killed after it.
pub fn one_tick(dir: &Path) -> Rc<RefCell<Told>> {
    let (mut tailer, told) = tailer(dir);
    tailer.tick().expect("a tick");
    told
}
