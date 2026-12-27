//! Writes the entries of the golden journals in `compat/journal/codec0` and `codec2` again,
//! through the Rust writer, so the Java tailer can be shown to read what Rust writes:
//!
//! ```text
//! cargo run -p r7-journal --example rewrite_corpus -- ../compat/journal /tmp/rust-journals
//! ```
//!
//! `<out>/codec0/segments` is written uncompressed and `<out>/codec2/segments` in zstd batches, each with the
//! segment size the Java generator used, so both rotate. The JournalCompatTest in r7-tailer
//! reads them with `-Dr7.compat.journal.rust=<out>` and expects exactly the lines it expects
//! of the Java-written cases.

use std::path::Path;

use r7_journal::{Shard, ShardConfig};

const SEGMENT_SIZE: u64 = 8 * 32 * 1024;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [corpus, out] = args.as_slice() else {
        return Err("usage: rewrite_corpus <compat/journal> <out>".into());
    };
    for (case, level) in [("codec0", 0), ("codec2", 1)] {
        let target = Path::new(out).join(case).join("segments");
        if target.exists() {
            std::fs::remove_dir_all(&target)?;
        }
        r7_journal::segment::create_directories(&target)?;
        let shard = Shard::open(&ShardConfig {
            dir: target.clone(),
            shard: 0,
            segment_size: SEGMENT_SIZE,
            pre_fault: false,
            compression_level: level,
        })?;
        let mut entries = 0;
        for segment in r7_journal::sealed_segments(&Path::new(corpus).join(case).join("segments"))? {
            let read = r7_journal::read_segment(&segment)?;
            if !read.scan.integrity.is_empty() {
                return Err(format!("{}: {:?}", segment.display(), read.scan.integrity).into());
            }
            for entry in read.records.iter().flat_map(|r| &r.entries) {
                shard.append(&entry.fb, &entry.raw)?;
                entries += 1;
            }
        }
        shard.close()?;
        // Like the Java generator: the writer's own bookkeeping is not part of the case
        for file in std::fs::read_dir(&target)? {
            let path = file?.path();
            if !path.to_str().is_some_and(|n| n.ends_with(".r7f")) {
                std::fs::remove_file(path)?;
            }
        }
        println!(
            "{case}: {entries} entries in {} segments",
            r7_journal::sealed_segments(&target)?.len()
        );
    }
    Ok(())
}
