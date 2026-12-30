//! What a sweep deletes and what it leaves.

use std::fs::{self, File, FileTimes};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use r7_config::server;
use r7_journal::progress::Checkpoints;
use r7_server::retention::Retention;
use serde_json::json;

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
const NOW: i64 = 1_800_000_000_000;

/// The journal directory `journals`, and next to it a checkpoint directory for each tailer.
struct Journals(PathBuf);

impl Journals {
    fn new(name: &str) -> Journals {
        let dir = std::env::temp_dir().join(format!("r7-retention-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("journals")).expect("a directory");
        Journals(dir)
    }

    fn file(&self, name: String) -> PathBuf {
        let path = self.0.join("journals").join(name);
        fs::write(&path, "").expect("written");
        path
    }

    fn sealed(&self, sequence: i64, age: i64) -> PathBuf {
        let at = NOW - age;
        self.file(format!("shard-0-{at}-{sequence}-{at}-{at}.r7f"))
    }

    /// The checkpoints of a tailer of shard 0.
    fn tailer(&self, name: &str, shard: serde_json::Value) {
        let checkpoints = json!({"version": 1, "shards": {"0": shard}}).to_string();
        Checkpoints::parse(checkpoints.as_bytes()).expect("valid");
        fs::create_dir_all(self.0.join(name)).expect("a directory");
        fs::write(self.0.join(name).join(".r7_checkpoints"), checkpoints).expect("written");
    }

    /// With `ttl` 7d and `min_age` 10m.
    fn retention(&self, tailers: &[&str]) -> Retention {
        self.retention_with("ttl: 7d", tailers)
    }

    fn retention_with(&self, ttl: &str, tailers: &[&str]) -> Retention {
        let dir = |name: &str| self.0.join(name).display().to_string();
        let tailers: Vec<String> = tailers.iter().map(|t| dir(t)).collect();
        let yaml = format!(
            "storage:\n  work_dir: {}\n  retention:\n    {ttl}\n    min_age: 10m\n    tailers: {tailers:?}\n",
            dir("journals")
        );
        let env = |name: &str| (name == "R7_FINGERPRINT_KEY").then(|| "k".repeat(40));
        let config = server::load(Path::new("server.yaml"), Some(&yaml), &env).expect("valid");
        Retention::new(&config.storage(), &env)
    }

    fn sweep(&self, tailers: &[&str]) -> usize {
        self.retention(tailers).sweep(NOW)
    }
}

impl Drop for Journals {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn only_expired_sealed_and_quarantined_segments_are_deleted() {
    let journals = Journals::new("expired");
    let old = NOW - 10 * DAY;
    let gone = [
        journals.sealed(1, 10 * DAY),
        journals.sealed(2, 7 * DAY + 1),
        journals.file(format!("shard-0-{old}-3-{old}-{old}.r7f.corrupt")),
        journals.file(format!("shard-0-{old}-4-{old}-{old}.r7f.corrupt.2")),
        journals.file(format!("shard-0-{old}-5.flux.corrupt")),
        journals.file(format!("shard-0-{old}-6.flux.corrupt.17")),
    ];
    let kept = [
        journals.sealed(7, MINUTE),
        journals.sealed(8, 7 * DAY),
        // Written until a minute ago
        journals.file(format!("shard-0-{old}-9-{old}-{}.r7f", NOW - MINUTE)),
        journals.file(format!("shard-0-{old}-10.flux")),
        journals.file(format!("shard-0-{old}-11.flux.corrupt.bak")),
        journals.file(format!("shard-0-{old}-12.flux.corrupt.")),
        journals.file(format!("backup-shard-0-{old}-13-{old}-{old}.r7f")),
        journals.file("shard-0.seq".to_owned()),
        journals.file("shard-not-a-timestamp.r7f".to_owned()),
        journals.file(".r7_checkpoints".to_owned()),
    ];
    fs::write(journals.0.join("journals/shard-0.seq"), "12").expect("written");
    let retention = journals.retention(&[]);
    assert_eq!(retention.sweep(NOW), gone.len());
    assert!(gone.iter().all(|p| !p.exists()));
    assert!(kept.iter().all(|p| p.exists()));
    assert_eq!(retention.sweep(NOW), 0);
}

#[test]
fn age_is_what_the_name_says_not_the_files_time() {
    let journals = Journals::new("age");
    let restored = journals.sealed(1, 10 * DAY);
    let fresh = journals.sealed(2, 0);
    let long_ago = SystemTime::now() - Duration::from_secs(400 * 24 * 60 * 60);
    let touched = File::options().write(true).open(&fresh).expect("open");
    touched.set_times(FileTimes::new().set_modified(long_ago)).expect("set");
    assert_eq!(journals.sweep(&[]), 1);
    assert!(!restored.exists() && fresh.exists());
}

#[test]
fn a_journal_directory_that_cannot_be_read_is_told() {
    let journals = Journals::new("missing");
    let retention = journals.retention(&[]);
    fs::remove_dir(journals.0.join("journals")).expect("removed");
    assert_eq!(retention.sweep(NOW), 0);
    let problem = retention.swept().problem.expect("a problem");
    assert!(problem.starts_with("Could not read "), "{problem}");
    let nothing_is_due = journals.retention_with("", &[]);
    nothing_is_due.sweep(NOW);
    let swept = nothing_is_due.swept();
    assert!(swept.at.is_some() && swept.problem.is_none(), "it does not look");
    fs::create_dir(journals.0.join("journals")).expect("a directory");
    retention.sweep(NOW);
    assert_eq!(retention.swept().problem, None);
}

#[test]
fn what_cannot_be_deleted_does_not_keep_the_rest() {
    let journals = Journals::new("undeletable");
    let old = NOW - 10 * DAY;
    let directory = journals
        .0
        .join("journals")
        .join(format!("shard-0-{old}-1-{old}-{old}.r7f"));
    fs::create_dir(&directory).expect("a directory");
    let segments = [journals.sealed(2, 10 * DAY), journals.sealed(3, 10 * DAY)];
    let retention = journals.retention(&[]);
    assert!(retention.swept().at.is_none());
    assert_eq!(retention.sweep(NOW), 2);
    let swept = retention.swept();
    assert!(swept.at.is_some() && swept.deleted == 2);
    let problem = swept.problem.expect("a problem");
    assert!(problem.starts_with("Could not delete shard-0-"), "{problem}");
    assert!(directory.exists() && segments.iter().all(|p| !p.exists()));
}

#[test]
fn a_segment_every_tailer_finished_goes_early() {
    let journals = Journals::new("early");
    journals.tailer(
        "json",
        json!({"segments": {"1": {"state": "finished"}, "2": {"state": "finished"}, "3": {"state": "reading", "offset": 4096, "next_sequence": 12}, "4": {"state": "finished"}}}),
    );
    journals.tailer("warc", json!({"segments": {"1": {"state": "finished"}, "2": {"state": "reading", "offset": 8192, "next_sequence": 7}, "4": {"state": "finished"}}}));
    let done = journals.sealed(1, HOUR);
    let kept = [
        journals.sealed(2, HOUR),
        journals.sealed(3, HOUR),
        // Younger than min_age
        journals.sealed(4, MINUTE),
        // Quarantined
        journals.file(format!("shard-0-{0}-1-{0}-{0}.r7f.corrupt", NOW - HOUR)),
    ];
    assert_eq!(journals.sweep(&["json", "warc"]), 1);
    assert!(!done.exists() && kept.iter().all(|p| p.exists()));
}

#[test]
fn a_segment_holding_the_start_of_an_open_exchange_is_kept() {
    let journals = Journals::new("open");
    journals.tailer(
        "json",
        json!({"segments": {"1": {"state": "finished"}, "2": {"state": "finished"}}, "open": {"segment": 2, "offset": 2048, "sequence": 7, "request_ids": ["req-x"]}}),
    );
    let (before, holding) = (journals.sealed(1, HOUR), journals.sealed(2, HOUR));
    assert_eq!(journals.sweep(&["json"]), 1);
    assert!(!before.exists() && holding.exists());
}

#[test]
fn a_tailer_without_checkpoints_leaves_the_ttl_alone_to_count() {
    let journals = Journals::new("absent");
    journals.tailer("json", json!({"segments": {"1": {"state": "finished"}}}));
    let (finished_by_one, expired) = (journals.sealed(1, HOUR), journals.sealed(0, 8 * DAY));
    let retention = journals.retention(&["json", "warc"]);
    assert_eq!(retention.sweep(NOW), 1);
    assert!(finished_by_one.exists() && !expired.exists());
    let problem = retention.swept().problem.expect("a problem");
    assert!(problem.starts_with("No readable checkpoint file in "), "{problem}");
    assert!(
        problem.ends_with("; deleting by ttl only until there is one"),
        "{problem}"
    );

    journals.tailer("warc", json!({"segments": {"1": {"state": "finished"}}}));
    assert_eq!(retention.sweep(NOW), 1, "the tailer is back");
    let swept = retention.swept();
    assert!(swept.problem.is_none() && swept.deleted == 2);
}

#[test]
fn without_a_ttl_only_what_every_tailer_finished_is_deleted() {
    let journals = Journals::new("no-ttl");
    let ages_ago = NOW - 1000 * DAY;
    let read = journals.sealed(1, 1000 * DAY);
    let kept = [
        journals.sealed(2, 1000 * DAY),
        journals.file(format!("shard-0-{ages_ago}-3-{ages_ago}-{ages_ago}.r7f.corrupt")),
    ];
    let nobody_reads = journals.retention_with("", &[]);
    assert_eq!(nobody_reads.sweep(NOW), 0);
    assert_eq!(nobody_reads.swept().problem, None);

    let retention = journals.retention_with("", &["json"]);
    assert_eq!(retention.sweep(NOW), 0);
    let problem = retention.swept().problem.expect("a problem");
    assert!(problem.ends_with("; deleting nothing until there is one"), "{problem}");

    journals.tailer("json", json!({"segments": {"1": {"state": "finished"}, "2": {"state": "reading", "offset": 4096, "next_sequence": 9}}}));
    assert_eq!(retention.sweep(NOW), 1);
    assert_eq!(retention.swept().problem, None);
    assert!(!read.exists() && kept.iter().all(|p| p.exists()));
}

/// What the log said while `f` ran on this thread, warnings and info lines.
fn logged(f: impl FnOnce()) -> String {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let writer = Arc::clone(&lines);
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(move || Lines(Arc::clone(&writer)))
        .finish();
    tracing::subscriber::with_default(subscriber, f);
    String::from_utf8(lines.lock().expect("lines").clone()).expect("UTF-8")
}

struct Lines(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Lines {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("lines").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_checkpoint_file_that_turns_up_is_told_once() {
    let journals = Journals::new("turns-up");
    let retention = journals.retention_with("", &["json"]);
    let missing = logged(|| {
        retention.sweep(NOW);
        retention.sweep(NOW);
    });
    assert_eq!(
        missing.matches("No readable checkpoint file in ").count(),
        1,
        "{missing}"
    );

    journals.tailer("json", json!({"segments": {"1": {"state": "finished"}}}));
    let found = logged(|| {
        retention.sweep(NOW);
        retention.sweep(NOW);
    });
    assert_eq!(
        found.matches("Found a readable checkpoint file in ").count(),
        1,
        "{found}"
    );
    assert!(
        found.contains("; deleting the segments every tailer is done with"),
        "{found}"
    );

    let from_the_start = journals.retention_with("", &["json"]);
    let quiet = logged(|| {
        from_the_start.sweep(NOW);
    });
    assert!(!quiet.contains("checkpoint"), "never missing, nothing to tell: {quiet}");
}
