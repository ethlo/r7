//! The tailer on journal segments nobody wrote.

use std::path::PathBuf;
use std::time::Duration;

use bytes::Bytes;
use r7_journal::Entry;
use r7_tailer::event;
use r7_tailer::exchange::{Exchange, ExchangeListener, Incomplete, Refusal};
use r7_tailer::integrity::Silent;
use r7_tailer::json::{Bodies, write_line};
use r7_tailer::reassembly::{Origin, Reassembler, ReassemblyOptions, Start};
use r7_tailer::tailer::{Stop, Tailer};

/// Every exchange as its line, which must be one JSON object
#[derive(Default)]
struct Lines(Vec<u8>);

impl Lines {
    fn write(&mut self, exchange: &Exchange, incomplete: Option<Incomplete>) -> Result<(), Refusal> {
        self.0.clear();
        write_line(&mut self.0, exchange, incomplete, Bodies::Inline, None);
        let line: serde_json::Result<serde::de::IgnoredAny> = serde_json::from_slice(&self.0);
        assert!(line.is_ok(), "not JSON: {:?}", String::from_utf8_lossy(&self.0));
        assert_eq!(self.0.iter().filter(|&&b| b == b'\n').count(), 1, "one line");
        Ok(())
    }
}

impl ExchangeListener for Lines {
    fn complete(&mut self, exchange: &Exchange) -> Result<(), Refusal> {
        self.write(exchange, None)
    }

    fn incomplete(&mut self, exchange: &Exchange, reason: Incomplete) -> Result<(), Refusal> {
        self.write(exchange, Some(reason))
    }
}

/// Few enough in flight that exchanges are evicted
const OPTIONS: ReassemblyOptions = ReassemblyOptions {
    max_age: Duration::from_secs(60),
    max_in_flight: 4,
};

/// A whole segment file, sealed or active (first byte 0 or 1), or the entries of one (2), each
/// as [`packed`] has it: the checksums of a segment keep a fuzzer from what is inside.
pub fn journal(data: &[u8]) {
    let Some((&which, rest)) = data.split_first() else {
        return;
    };
    match which % 3 {
        0 => segment("shard-0-1-1-1-2.r7f", rest),
        1 => segment("shard-0-1-1.flux", rest),
        _ => entries(rest),
    }
}

fn segment(name: &str, bytes: &[u8]) {
    let dir = Dir::new();
    std::fs::write(dir.0.join(name), bytes).expect("written");
    let mut tailer = Tailer::open(&dir.0, &dir.0, Lines::default(), Silent, OPTIONS, Stop::default()).expect("opened");
    // Damage in an active segment is looked at twice
    for _ in 0..3 {
        tailer.tick().expect("only the disk can fail a tick");
    }
    tailer.shutdown();
    let mut again = Tailer::open(&dir.0, &dir.0, Lines::default(), Silent, OPTIONS, Stop::default())
        .expect("its own checkpoints are read");
    again.tick().expect("only the disk can fail a tick");
}

fn entries(mut data: &[u8]) {
    let mut reassembler = Reassembler::new(Lines::default(), OPTIONS);
    let mut sequence = 0;
    while let Some((lengths, rest)) = data.split_first_chunk::<4>() {
        let [a, b, c, d] = *lengths;
        let (fb, raw) = (u16::from_be_bytes([a, b]).into(), u16::from_be_bytes([c, d]).into());
        let (fb, rest) = rest.split_at(rest.len().min(fb));
        let (raw, rest) = rest.split_at(rest.len().min(raw));
        data = rest;
        sequence += 1;
        let entry = Entry {
            sequence,
            fb: Bytes::copy_from_slice(fb),
            raw: Bytes::copy_from_slice(raw),
        };
        let Ok(Some(event)) = event::decode(&entry) else {
            continue;
        };
        let start = Start {
            segment: 1,
            offset: 0,
            sequence: sequence.into(),
        };
        reassembler
            .event(&mut Silent, Origin { shard: 0, start }, event)
            .expect("nothing is refused");
    }
    let _ = reassembler.resume_points();
}

/// `entries` for the target, those of 64 KB and more left out
pub fn packed<'a>(entries: impl Iterator<Item = &'a Entry>) -> Vec<u8> {
    let mut out = vec![2];
    for entry in entries {
        let (Ok(fb), Ok(raw)) = (u16::try_from(entry.fb.len()), u16::try_from(entry.raw.len())) else {
            continue;
        };
        out.extend(fb.to_be_bytes());
        out.extend(raw.to_be_bytes());
        out.extend(&entry.fb);
        out.extend(&entry.raw);
    }
    out
}

struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("r7-fuzz-journal-{}-{n}", std::process::id()));
        std::fs::create_dir(&dir).expect("created");
        Dir(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
