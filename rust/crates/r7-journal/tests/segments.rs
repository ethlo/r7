//! The writer, the reader and recovery against each other and against the golden journals the
//! Java writer made (`compat/journal`).

use std::fs;
use std::path::{Path, PathBuf};

use r7_journal::format::{self, Preamble, SEAL_FLAG_RETAIN};
use r7_journal::reader::{Fragments, Read, Tail};
use r7_journal::recovery::{self, Event};
use r7_journal::segment::{Provider, Segment};
use r7_journal::{Integrity, Shard, ShardConfig};

const BLOCK: u64 = format::DEFAULT_BLOCK_SIZE as u64;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("r7-journal-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    r7_journal::segment::create_directories(&dir).expect("temp dir");
    dir
}

fn corpus(case: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../compat/journal")
        .join(case)
        .join("segments")
}

/// Entries of every size the writer treats differently: tiny, a block and more (split), larger
/// than a stage (a batch of its own), and some with raw payloads.
type Entries = Vec<(Vec<u8>, Vec<u8>)>;

/// Bytes zstd cannot shrink much, so compressed segments still fill.
fn noise(len: usize, seed: usize) -> Vec<u8> {
    let mut x = (seed as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn entries() -> Entries {
    let sizes = [1usize, 40, 300, 5_000, 31_000, 33_000, 70_000, 12, 16_000, 100_000, 7];
    sizes
        .iter()
        .enumerate()
        .map(|(i, &size)| (noise(size.min(2_000), i), noise(size.saturating_sub(2_000), i + 100)))
        .collect()
}

fn written(dir: &Path, level: i32, segment_size: u64) -> Entries {
    let shard = Shard::open(&ShardConfig {
        dir: dir.to_path_buf(),
        shard: 3,
        segment_size,
        pre_fault: level == 0,
        compression_level: level,
    })
    .expect("shard opens");
    let mut all = Vec::new();
    for round in 0..4 {
        for (fb, raw) in entries() {
            let fb = [fb, vec![round]].concat();
            assert_eq!(shard.append(&fb, &raw).expect("appended"), 12 + fb.len() + raw.len());
            all.push((fb, raw));
        }
    }
    shard.close().expect("closed");
    assert!(matches!(
        shard.append(b"late", b""),
        Err(r7_journal::JournalError::Closed)
    ));
    all
}

fn read_back(dir: &Path) -> (Entries, usize) {
    let segments = r7_journal::sealed_segments(dir).expect("listed");
    let mut entries = Vec::new();
    for path in &segments {
        let r7_journal::SegmentRead {
            preamble,
            records,
            scan,
        } = r7_journal::read_segment(path).expect("readable");
        assert!(scan.integrity.is_empty(), "{}: {:?}", path.display(), scan.integrity);
        let seal = preamble.seal.expect("sealed");
        assert_eq!(
            (
                seal.entry_count,
                u64::from(seal.last_sequence),
                seal.data_end,
                seal.flags
            ),
            (scan.entry_count, scan.entry_count, scan.data_end, 0)
        );
        let sequences: Vec<u32> = records
            .iter()
            .flat_map(|r| r.entries.iter().map(|e| e.sequence))
            .collect();
        assert_eq!(
            sequences,
            (1..=sequences.len() as u32).collect::<Vec<_>>(),
            "Sequences start at 1 in every segment"
        );
        entries.extend(
            records
                .into_iter()
                .flat_map(|r| r.entries)
                .map(|e| (e.fb.to_vec(), e.raw.to_vec())),
        );
    }
    (entries, segments.len())
}

#[test]
fn uncompressed_entries_read_back_as_written_across_rotations() {
    let dir = temp_dir("codec0");
    let all = written(&dir, 0, 256 * 1024);
    let (read, segments) = read_back(&dir);
    assert_eq!(read, all);
    assert!(segments > 2, "{segments} segments");
    for path in r7_journal::sealed_segments(&dir).expect("listed") {
        assert_eq!(
            r7_journal::read_segment(&path).expect("readable").preamble.codec,
            format::CODEC_NONE
        );
    }
}

#[test]
fn compressed_entries_read_back_as_written_across_rotations() {
    let dir = temp_dir("codec2");
    let all = written(&dir, 3, 256 * 1024);
    let (read, segments) = read_back(&dir);
    assert_eq!(read, all);
    assert!(segments > 2, "{segments} segments");
}

#[test]
fn small_entries_share_a_batch_until_the_stage_fills() {
    let dir = temp_dir("batching");
    let shard = Shard::open(&ShardConfig {
        dir: dir.clone(),
        shard: 0,
        segment_size: 1 << 20,
        pre_fault: false,
        compression_level: 1,
    })
    .expect("shard opens");
    shard.hold_batches_until_full();
    // 100 entries of 1000 bytes: 1012 each, 32 to a 32 KB stage
    for i in 0..100u8 {
        shard.append(&[i; 1000], b"").expect("staged");
    }
    shard.flush().expect("flushed");
    let (path, _) = shard.active().expect("active");
    let bytes = fs::read(&path).expect("read");
    let p = Preamble::parse(&bytes).expect("preamble");
    let mut batches = Vec::new();
    r7_journal::reader::scan(
        &Fragments::new(bytes.as_slice(), bytes.len() as u64, p.block_size, p.codec),
        Tail::Uncommitted,
        |r| batches.push(r.entries.len()),
    );
    assert_eq!(batches, vec![32, 32, 32, 4]);
    shard.close().expect("closed");
}

#[test]
fn an_emptied_directory_does_not_give_its_numbers_out_again() {
    let dir = temp_dir("emptied");
    written(&dir, 1, 256 * 1024);
    let before: Vec<u64> = numbers(&dir);
    for file in fs::read_dir(&dir).expect("listed") {
        fs::remove_file(file.expect("entry").path()).expect("removed");
    }
    written(&dir, 1, 256 * 1024);
    let after = numbers(&dir);
    assert!(before.iter().all(|n| !after.contains(n)), "{after:?} after {before:?}");
    assert!([&before, &after].iter().all(|n| (1 << 40..1 << 53).contains(&n[0])));

    // A directory that has its counter goes on from it, also an earlier version's, from 1
    fs::remove_dir_all(&dir).expect("removed");
    fs::create_dir_all(&dir).expect("created");
    fs::write(dir.join("shard-3.seq"), "7").expect("written");
    written(&dir, 1, 256 * 1024);
    assert_eq!(numbers(&dir)[0], 8);
}

#[test]
fn the_files_beside_the_segments_are_the_java_writers() {
    let dir = temp_dir("bookkeeping");
    written(&dir, 1, 256 * 1024);
    let seq = fs::read_to_string(dir.join("shard-3.seq")).expect("sequence marker");
    let segments = r7_journal::sealed_segments(&dir).expect("listed");
    let numbers = numbers(&dir);
    assert!(numbers.windows(2).all(|pair| pair[1] == pair[0] + 1), "{numbers:?}");
    // One more number was taken by the warmed segment no writer used, deleted at close
    assert_eq!(
        Some(seq.parse().expect("a number")),
        numbers.last().map(|last| last + 1)
    );
    let ctl = fs::read(dir.join("shard-3.ctl")).expect("commit signal");
    assert_eq!((ctl.len(), &ctl[0..4]), (64, &b"R7CS"[..]));
    assert!(u64::from_be_bytes(ctl[8..16].try_into().expect("8")) > 0);
    assert!(
        !fs::read_dir(&dir).expect("listed").any(|e| e
            .expect("entry")
            .path()
            .to_str()
            .expect("utf-8")
            .ends_with(".flux"))
    );
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        fs::metadata(&segments[0]).expect("meta").permissions().mode() & 0o777,
        0o640
    );
    // A restart numbers on from the marker, so no name is ever reused
    let next = Provider::new(&dir, 3, 64 * 1024, false)
        .expect("provider")
        .create()
        .expect("created");
    let name = fs::read_dir(&dir)
        .expect("listed")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().into_string().expect("utf-8"))
        .find(|n| n.ends_with(".flux"))
        .expect("a warmed file");
    let last = numbers.last().expect("segments");
    assert!(name.ends_with(&format!("-{}.flux", last + 2)), "{name}");
    next.discard();
}

#[test]
fn an_entry_no_segment_can_hold_is_refused_and_the_shard_carries_on() {
    let dir = temp_dir("too-large");
    for level in [0, 1] {
        r7_journal::segment::create_directories(&dir.join(level.to_string())).expect("dir");
        let shard = Shard::open(&ShardConfig {
            dir: dir.join(level.to_string()),
            shard: 0,
            segment_size: 64 * 1024,
            pre_fault: false,
            compression_level: level,
        })
        .expect("shard opens");
        assert!(matches!(
            shard.append(&vec![1; 70_000], b""),
            Err(r7_journal::JournalError::TooLarge(_))
        ));
        shard.append(b"fits", b"").expect("a later entry is taken");
        shard.close().expect("closed");
    }
}

/// The golden journals of `compat/journal` read as the Java tailer read them: every entry, in
/// order, and the damage it reported where it reported it.
#[test]
fn the_golden_journals_read_as_the_java_reader_read_them() {
    for case in ["codec0", "codec2"] {
        let mut count = 0;
        for path in r7_journal::sealed_segments(&corpus(case)).expect("listed") {
            let r7_journal::SegmentRead { preamble, scan, .. } = r7_journal::read_segment(&path).expect("readable");
            assert!(scan.integrity.is_empty(), "{case}: {:?}", scan.integrity);
            assert_eq!(preamble.seal.expect("sealed").entry_count, scan.entry_count);
            count += scan.entry_count;
        }
        assert_eq!(count, 289, "{case}");
    }
    let first = |case: &str| r7_journal::sealed_segments(&corpus(case)).expect("listed").remove(0);
    let crc = r7_journal::read_segment(&first("damaged-crc")).expect("readable").scan;
    assert_eq!(
        crc.integrity,
        vec![
            Integrity::CorruptRegion {
                offset: 1024,
                bytes_skipped: 35520,
                reason: "checksum mismatch".into()
            },
            Integrity::EntriesMissing {
                offset: 36544,
                expected: 1,
                found: 35
            },
        ]
    );
    let zeroed = r7_journal::read_segment(&first("damaged-zeroed-block"))
        .expect("readable")
        .scan;
    assert_eq!(
        zeroed.integrity,
        vec![
            Integrity::CorruptRegion {
                offset: 23103,
                bytes_skipped: 49245,
                reason: "split entry is missing its continuation at offset 32768".into()
            },
            Integrity::EntriesMissing {
                offset: 72348,
                expected: 34,
                found: 70
            },
        ]
    );
}

/// The damage the Java tailer reported in the golden journals, as the seal record and the end
/// of the data show it.
#[test]
fn a_sealed_segment_reports_damage_at_its_end_and_against_its_seal_as_the_java_reader_did() {
    let first = |case: &str| r7_journal::sealed_segments(&corpus(case)).expect("listed").remove(0);
    let truncated = r7_journal::read_segment(&first("damaged-truncated"))
        .expect("readable")
        .scan;
    assert_eq!(
        truncated.integrity,
        vec![
            Integrity::CorruptRegion {
                offset: 40960,
                bytes_skipped: 217571,
                reason: "declared data end lies outside the file".into()
            },
            Integrity::CorruptRegion {
                offset: 36544,
                bytes_skipped: 4416,
                reason: "fragment runs past the end of the data".into()
            },
            Integrity::EntriesMissing {
                offset: 0,
                expected: 35,
                found: 213
            },
        ]
    );
    let unsealed = r7_journal::read_segment(&first("damaged-no-seal"))
        .expect("readable")
        .scan;
    assert_eq!(
        unsealed.integrity,
        vec![
            Integrity::CorruptRegion {
                offset: 258531,
                bytes_skipped: 3613,
                reason: "unwritten region in a sealed segment".into()
            },
            Integrity::CorruptRegion {
                offset: 0,
                bytes_skipped: 0,
                reason: "sealed segment carries no seal record".into()
            },
        ]
    );
}

#[test]
fn a_batch_with_a_negative_length_is_damage_not_a_panic() {
    let dir = temp_dir("negative-length");
    let shard = Shard::open(&ShardConfig {
        dir: dir.clone(),
        shard: 0,
        segment_size: 1 << 20,
        pre_fault: false,
        compression_level: 1,
    })
    .expect("shard opens");
    shard.close().expect("closed");
    // A batch whose one entry declares FBLen -1, compressed and framed correctly
    let mut plain = Vec::new();
    plain.extend_from_slice(&1u32.to_be_bytes());
    plain.extend_from_slice(&u32::MAX.to_be_bytes());
    plain.extend_from_slice(&0u32.to_be_bytes());
    let frame = zstd::bulk::compress(&plain, 1).expect("compressed");
    let mut content = Vec::new();
    content.extend_from_slice(&(plain.len() as u32).to_be_bytes());
    content.extend_from_slice(&1u32.to_be_bytes());
    content.extend_from_slice(&frame);
    let warmed = Provider::new(&dir, 1, 1 << 20, false)
        .expect("provider")
        .create()
        .expect("created");
    let mut segment =
        Segment::start(warmed, 1 << 20, format::DEFAULT_BLOCK_SIZE, format::CODEC_ZSTD_BATCH).expect("started");
    segment.place(&content, 1).expect("placed");
    let bytes = fs::read(segment.path()).expect("read");
    let fragments = Fragments::new(bytes.as_slice(), bytes.len() as u64, BLOCK, format::CODEC_ZSTD_BATCH);
    assert!(
        matches!(fragments.read(1024), Read::Damaged { problem, .. } if problem.starts_with("inconsistent lengths in batch entry 0"))
    );
}

#[test]
fn recovery_keeps_the_seal_of_a_segment_sealed_before_its_rename() {
    let dir = temp_dir("recovery-sealed");
    let (path, end) = unsealed(&dir, &[b"one", b"two"]);
    // The writer sealed it saying three entries, the last page of which never reached the
    // device, and stopped before the rename
    let seal = format::Seal {
        entry_count: 3,
        last_sequence: 3,
        data_end: end + 40,
        flags: 0,
    };
    r7_journal::segment::stamp_seal(&fs::OpenOptions::new().write(true).open(&path).expect("open"), &seal)
        .expect("sealed");
    let events = recovery::recover(&dir).expect("recovered");
    let Event::Recovered { segment, records, .. } = &events[0] else {
        panic!("{events:?}")
    };
    assert_eq!(*records, 3);
    let read = r7_journal::read_segment(&dir.join(segment)).expect("readable");
    assert_eq!(read.preamble.seal, Some(seal), "the writer's own account stays");
    assert_eq!(
        read.scan.integrity.last(),
        Some(&Integrity::EntriesMissing {
            offset: 0,
            expected: 3,
            found: 4
        })
    );
}

#[test]
fn quarantine_never_replaces_an_earlier_quarantined_copy() {
    let dir = temp_dir("quarantine-exhausted");
    let file = dir.join("shard-0-1-1.flux");
    fs::write(&file, b"short").expect("written");
    fs::write(dir.join("shard-0-1-1.flux.corrupt"), b"first").expect("written");
    for n in 2..1000 {
        fs::write(dir.join(format!("shard-0-1-1.flux.corrupt.{n}")), b"earlier").expect("written");
    }
    assert!(recovery::recover(&dir).expect("ran").is_empty());
    assert_eq!(fs::read(&file).expect("left in place"), b"short");
    assert_eq!(fs::read(dir.join("shard-0-1-1.flux.corrupt")).expect("kept"), b"first");
}

#[test]
fn a_sealed_segment_cut_short_inside_a_fragment_header_reports_the_suffix() {
    let dir = temp_dir("cut-mid-header");
    let (path, end) = unsealed(&dir, &[b"one", b"two"]);
    let seal = format::Seal {
        entry_count: 3,
        last_sequence: 3,
        data_end: end + 4,
        flags: 0,
    };
    let file = fs::OpenOptions::new().write(true).open(&path).expect("open");
    // Four bytes of a third record: its magic, far short of a header
    use std::os::unix::fs::FileExt;
    file.write_all_at(&format::FRAGMENT_MAGIC.to_be_bytes(), end)
        .expect("written");
    r7_journal::segment::stamp_seal(&file, &seal).expect("sealed");
    let read = r7_journal::read_segment(&path).expect("readable");
    assert_eq!(
        read.scan.integrity,
        vec![
            Integrity::CorruptRegion {
                offset: end,
                bytes_skipped: 4,
                reason: "truncated entry at the end of a sealed segment".into()
            },
            Integrity::EntriesMissing {
                offset: 0,
                expected: 3,
                found: 4
            },
        ]
    );
}

/// Reads fail past a point, as a device error would, and are counted.
struct FailingPast(Vec<u8>, u64, std::cell::Cell<u32>);

impl r7_journal::reader::Source for FailingPast {
    fn len(&self) -> u64 {
        self.0.len() as u64
    }
    fn read_at(&self, buf: &mut [u8], at: u64) -> std::io::Result<()> {
        if at + buf.len() as u64 > self.1 {
            self.2.set(self.2.get() + 1);
            return Err(std::io::Error::other("device error"));
        }
        buf.copy_from_slice(&self.0[at as usize..at as usize + buf.len()]);
        Ok(())
    }
}

#[test]
fn bytes_that_cannot_be_read_stop_the_reading_and_are_not_damage() {
    let dir = temp_dir("read-error");
    let (path, end) = unsealed(&dir, &[b"one", b"two", b"three"]);
    let bytes = fs::read(&path).expect("read");
    let whole = bytes.len() as u64;
    let source = FailingPast(bytes, end - 10, Default::default());
    let fragments = Fragments::new(&source, whole, BLOCK, format::CODEC_NONE);
    let mut seen = 0;
    let scan = r7_journal::reader::scan(&fragments, Tail::Final, |_| seen += 1);
    assert_eq!(seen, 2, "the records before the failure");
    assert!(scan.integrity.is_empty(), "{:?}", scan.integrity);
    assert_eq!(
        fragments.take_failure().expect("the failure").to_string(),
        "device error"
    );
    assert_eq!(source.2.get(), 1, "a failing disk is not asked for every later block");
}

/// A segment written and never sealed, as a stop leaves it.
fn unsealed(dir: &Path, contents: &[&[u8]]) -> (PathBuf, u64) {
    let warmed = Provider::new(dir, 0, 256 * 1024, false)
        .expect("provider")
        .create()
        .expect("created");
    let mut segment =
        Segment::start(warmed, 256 * 1024, format::DEFAULT_BLOCK_SIZE, format::CODEC_NONE).expect("started");
    for content in contents {
        let mut entry = Vec::new();
        entry.extend_from_slice(&segment.next_sequence().to_be_bytes());
        entry.extend_from_slice(&(content.len() as u32).to_be_bytes());
        entry.extend_from_slice(&0u32.to_be_bytes());
        entry.extend_from_slice(content);
        segment.place(&entry, 1).expect("placed");
    }
    (segment.path().to_path_buf(), segment.position())
}

#[test]
fn recovery_seals_at_the_last_valid_entry_and_counts_only_content_as_discarded() {
    let dir = temp_dir("recovery");
    let big = vec![9u8; 40_000];
    let (path, end) = unsealed(&dir, &[b"one", &big, b"three"]);
    // A torn entry after the last one: bytes, but no magic
    {
        use std::os::unix::fs::FileExt;
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open")
            .write_all_at(&[0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 40], end)
            .expect("torn");
    }
    let events = recovery::recover(&dir).expect("recovered");
    let Event::Recovered {
        segment,
        data_end,
        discarded_bytes,
        records,
    } = &events[0]
    else {
        panic!("{events:?}")
    };
    assert_eq!(
        (events.len(), *data_end, *discarded_bytes, *records),
        (1, end, 12, 3),
        "{events:?}"
    );
    let r7_journal::SegmentRead { preamble, records, .. } =
        r7_journal::read_segment(&dir.join(segment)).expect("sealed");
    let seal = preamble.seal.expect("seal record");
    assert_eq!(
        (seal.entry_count, seal.last_sequence, seal.data_end, seal.flags),
        (3, 3, end, 0)
    );
    assert_eq!(records[1].entries[0].fb, big);
    assert_eq!(
        fs::metadata(dir.join(segment)).expect("meta").len(),
        256 * 1024,
        "the tail stays"
    );
}

#[test]
fn recovery_reports_a_hole_and_keeps_the_entries_after_it() {
    let dir = temp_dir("recovery-hole");
    let filler = vec![5u8; 10_000];
    let contents: Vec<&[u8]> = std::iter::repeat_n(filler.as_slice(), 10).collect();
    let (path, _) = unsealed(&dir, &contents);
    // A page that never reached the device: the second block reads back as zeroes
    {
        use std::os::unix::fs::FileExt;
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open")
            .write_all_at(&vec![0; BLOCK as usize], BLOCK)
            .expect("zeroed");
    }
    let events = recovery::recover(&dir).expect("recovered");
    let integrity: Vec<&Integrity> = events
        .iter()
        .filter_map(|e| {
            if let Event::Integrity { event, .. } = e {
                Some(event)
            } else {
                None
            }
        })
        .collect();
    assert!(matches!(integrity[0], Integrity::CorruptRegion { .. }), "{integrity:?}");
    assert!(
        // Three entries fit the first block; the fourth starts there and continues into the
        // lost one, and the seventh is the last to touch it
        matches!(
            integrity[1],
            Integrity::EntriesMissing {
                expected: 4,
                found: 8,
                ..
            }
        ),
        "{integrity:?}"
    );
    let Some(Event::Recovered { records, .. }) = events.last() else {
        panic!("{events:?}")
    };
    assert!(*records > 2 && *records < 10, "{records}");
}

#[test]
fn recovery_deletes_what_was_never_written_and_quarantines_what_it_cannot_read() {
    let dir = temp_dir("recovery-quarantine");
    let emptied = dir.join("shard-0-1-1.flux");
    let warmed = dir.join("shard-0-4-4.flux");
    fs::write(&emptied, vec![0u8; 64 * 1024]).expect("written");
    fs::write(&warmed, vec![0u8; 64 * 1024]).expect("written");
    let lost_header = dir.join("shard-0-2-2.flux");
    let mut bytes = vec![0u8; 64 * 1024];
    bytes[40_000] = 1;
    fs::write(&lost_header, &bytes).expect("written");
    let v1 = dir.join("shard-0-3-3.flux");
    let mut preamble = Preamble::encode(3, 0, format::DEFAULT_BLOCK_SIZE, 0);
    preamble[5] = 1;
    preamble.resize(64 * 1024, 0);
    fs::write(&v1, &preamble).expect("written");
    let events = recovery::recover(&dir).expect("recovered");
    assert_eq!(
        events,
        vec![
            Event::CameBackEmpty {
                segment: "shard-0-1-1.flux".into()
            },
            Event::Quarantined {
                segment: "shard-0-2-2.flux".into(),
                reason:
                    "preamble is unwritten but the file is not empty — its header was lost while later data survived"
                        .into()
            },
            Event::Quarantined {
                segment: "shard-0-3-3.flux".into(),
                reason: "unsupported format version 1 (this build writes and reads version 2)".into()
            },
        ]
    );
    assert!(!emptied.exists() && !warmed.exists());
    assert!(dir.join("shard-0-2-2.flux.corrupt").exists() && dir.join("shard-0-3-3.flux.corrupt").exists());
}

#[test]
fn a_regression_stops_recovery_and_marks_the_segment_retain() {
    let dir = temp_dir("recovery-regression");
    let (path, _) = unsealed(&dir, &[b"one", b"two", b"three"]);
    // Rewrite the third entry's Sequence to 1, with a CRC that matches: intact, but backwards
    let bytes = fs::read(&path).expect("read");
    let third = 1024 + (16 + 15) * 2;
    let mut fragment = bytes[third as usize..third as usize + 16 + 17].to_vec();
    fragment[16..20].copy_from_slice(&1u32.to_be_bytes());
    let crc = format::fragment_crc(&fragment[..16], &fragment[16..]);
    fragment[12..16].copy_from_slice(&crc.to_be_bytes());
    use std::os::unix::fs::FileExt;
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("open")
        .write_all_at(&fragment, third)
        .expect("rewritten");
    let events = recovery::recover(&dir).expect("recovered");
    assert!(events.contains(&Event::Integrity {
        segment: path.file_name().expect("name").to_str().expect("utf-8").into(),
        event: Integrity::SequenceRegression {
            offset: third,
            expected: 3,
            found: 1
        }
    }));
    let sealed = r7_journal::sealed_segments(&dir).expect("listed").remove(0);
    let seal = r7_journal::read_segment(&sealed)
        .expect("read")
        .preamble
        .seal
        .expect("sealed");
    assert_eq!(
        (seal.entry_count, seal.data_end, seal.flags),
        (2, third, SEAL_FLAG_RETAIN)
    );
}

/// design/journal-format.md §6.1: a complete, CRC-valid fragment carried inside a payload is never delivered,
/// even when damage leaves the reader looking for framing, while the genuine entries after the
/// next block boundary are.
#[test]
fn a_fragment_forged_inside_a_payload_is_never_read_as_framing() {
    let dir = temp_dir("forged");
    // A forged FULL entry with Sequence 2, its CRC right
    let mut forged_content = Vec::new();
    forged_content.extend_from_slice(&2u32.to_be_bytes());
    forged_content.extend_from_slice(&6u32.to_be_bytes());
    forged_content.extend_from_slice(&0u32.to_be_bytes());
    forged_content.extend_from_slice(b"FORGED");
    let mut forged = vec![0u8; 16];
    forged[0..4].copy_from_slice(&format::FRAGMENT_MAGIC.to_be_bytes());
    forged[4] = format::FULL;
    forged[8..12].copy_from_slice(&(forged_content.len() as u32).to_be_bytes());
    let crc = format::fragment_crc(&forged, &forged_content);
    forged[12..16].copy_from_slice(&crc.to_be_bytes());
    forged.extend_from_slice(&forged_content);
    let payload: Vec<u8> = forged.iter().copied().cycle().take(20_000).collect();
    let (path, _) = unsealed(&dir, &[&payload, &payload, b"after the boundary", b"and another"]);
    // Damage the first entry's CRC
    use std::os::unix::fs::FileExt;
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("open")
        .write_all_at(&[0xFF], 1024 + 16 + 100)
        .expect("damaged");
    let bytes = fs::read(&path).expect("read");
    let fragments = Fragments::new(bytes.as_slice(), bytes.len() as u64, BLOCK, format::CODEC_NONE);
    assert!(matches!(fragments.read(1024), Read::Damaged { .. }));
    let mut delivered: Vec<Vec<u8>> = Vec::new();
    r7_journal::reader::scan(&fragments, Tail::Uncommitted, |r| {
        delivered.extend(r.entries.into_iter().map(|e| e.fb.to_vec()))
    });
    let delivered: Vec<&[u8]> = delivered.iter().map(Vec::as_slice).collect();
    assert!(!delivered.contains(&&b"FORGED"[..]), "a forged entry was delivered");
    assert_eq!(delivered.last().copied(), Some(&b"and another"[..]));
    assert!(delivered.contains(&&b"after the boundary"[..]));
}

/// The segment of `shard` in `dir` holding one batch, compressed and framed correctly, of empty
/// entries with these Sequences.
fn batch_of(dir: &Path, sequences: &[u32]) -> Segment {
    let mut plain = Vec::new();
    for sequence in sequences {
        plain.extend_from_slice(&sequence.to_be_bytes());
        plain.extend_from_slice(&[0; 8]);
    }
    let mut content = Vec::new();
    content.extend_from_slice(&(plain.len() as u32).to_be_bytes());
    content.extend_from_slice(&(sequences.len() as u32).to_be_bytes());
    content.extend_from_slice(&zstd::bulk::compress(&plain, 1).expect("compressed"));
    let mut segment = started(dir, format::CODEC_ZSTD_BATCH);
    segment.place(&content, sequences.len() as u32).expect("placed");
    segment
}

fn started(dir: &Path, codec: u16) -> Segment {
    let warmed = Provider::new(dir, 1, 1 << 20, false)
        .expect("provider")
        .create()
        .expect("created");
    Segment::start(warmed, 1 << 20, format::DEFAULT_BLOCK_SIZE, codec).expect("started")
}

#[test]
fn nothing_follows_the_highest_sequence_in_a_batch() {
    let highest = i32::MAX as u32;
    for (sequences, problem) in [
        ([u32::MAX, 0], "batch entry 1 has Sequence 0 after -1"),
        (
            [highest, highest + 1],
            "batch entry 1 has Sequence -2147483648 after 2147483647",
        ),
    ] {
        let segment = batch_of(&temp_dir("batch-overflow"), &sequences);
        let bytes = fs::read(segment.path()).expect("read");
        let fragments = Fragments::new(bytes.as_slice(), bytes.len() as u64, BLOCK, format::CODEC_ZSTD_BATCH);
        match fragments.read(1024) {
            Read::Damaged { problem: found, .. } => assert_eq!(found, problem),
            _ => panic!("{sequences:?} is read"),
        }
    }
}

#[test]
fn segments_are_found_under_a_directory_whose_name_is_not_utf_8() {
    use std::os::unix::ffi::OsStrExt;
    let dir = temp_dir("not-utf-8").join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
    r7_journal::segment::create_directories(&dir).expect("temp dir");
    unsealed(&dir, &[b"one"]);
    assert_eq!(recovery::recover(&dir).expect("recovered").len(), 1);
    assert_eq!(r7_journal::sealed_segments(&dir).expect("listed").len(), 1);
}

/// The count does not start over after the highest Sequence: a duplicate behind it is not read.
#[test]
fn a_sequence_no_segment_reaches_stops_the_scan() {
    let mut segment = started(&temp_dir("sequence-overflow"), format::CODEC_NONE);
    for sequence in [1u32, u32::MAX, 1] {
        let mut content = sequence.to_be_bytes().to_vec();
        content.extend_from_slice(&[0; 8]);
        segment.place(&content, 1).expect("placed");
    }
    let bytes = fs::read(segment.path()).expect("read");
    let fragments = Fragments::new(bytes.as_slice(), bytes.len() as u64, BLOCK, format::CODEC_NONE);
    let mut seen = Vec::new();
    let scan = r7_journal::reader::scan(&fragments, Tail::Uncommitted, |r| {
        seen.extend(r.entries.iter().map(|e| e.sequence));
    });
    assert!(scan.stopped_on_regression);
    assert_eq!((seen, scan.last_sequence), (vec![1], 1));
}

#[test]
fn dropping_the_last_handle_closes_the_shard() {
    for level in [0, 1] {
        let dir = temp_dir(&format!("dropped-{level}"));
        let shard = Shard::open(&ShardConfig {
            dir: dir.clone(),
            shard: 0,
            segment_size: 1 << 20,
            pre_fault: false,
            compression_level: level,
        })
        .expect("shard opens");
        let other = shard.clone();
        shard.append(b"one", b"").expect("appended");
        drop(shard);
        other.append(b"two", b"").expect("still open");
        drop(other);

        let segments = r7_journal::sealed_segments(&dir).expect("listed");
        assert_eq!(segments.len(), 1, "level {level}");
        let read = r7_journal::read_segment(&segments[0]).expect("readable");
        assert_eq!(read.scan.entry_count, 2);
        let names: Vec<_> = fs::read_dir(&dir)
            .expect("listed")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert!(
            !names
                .iter()
                .any(|n| n.to_string_lossy().ends_with(format::ACTIVE_EXTENSION)),
            "{names:?}"
        );
    }
}

fn one_entry(dir: &Path) -> Result<(), r7_journal::JournalError> {
    let shard = open(dir)?;
    shard.append(b"entry", b"")?;
    Ok(shard.close()?)
}

fn open(dir: &Path) -> std::io::Result<Shard> {
    Shard::open(&ShardConfig {
        dir: dir.to_path_buf(),
        shard: 0,
        segment_size: 64 * 1024,
        pre_fault: false,
        compression_level: 1,
    })
}

/// The number in `shard-<shard>-<opened>-<number>-...`: the tailer keys its checkpoints by it.
fn numbers(dir: &Path) -> Vec<u64> {
    r7_journal::sealed_segments(dir)
        .expect("listed")
        .iter()
        .map(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).expect("utf-8");
            name.split('-').nth(3).expect("a number").parse().expect("a number")
        })
        .collect()
}

/// A number used again would have a new segment resumed at the offset of a dead one, so it goes
/// on over restarts, also when every segment has been read and deleted.
#[test]
fn segments_are_never_numbered_twice() {
    let dir = temp_dir("numbers");
    for _ in 0..3 {
        one_entry(&dir).expect("journaled");
    }
    let used = numbers(&dir);
    assert_eq!(used.len(), 3);
    assert!(used.is_sorted_by(|a, b| a < b), "{used:?}");
    for path in r7_journal::sealed_segments(&dir).expect("listed") {
        fs::remove_file(path).expect("deleted");
    }
    one_entry(&dir).expect("journaled");
    assert!(numbers(&dir)[0] > used[2]);
}

/// A journal that cannot make segments says so when it opens, instead of waiting for one.
#[test]
fn a_journal_that_cannot_create_segments_fails() {
    let dir = temp_dir("no-segments");
    // In the way of the marker that a segment's number is recorded in before the file is made
    fs::create_dir(dir.join("shard-0.seq.tmp")).expect("created");
    assert!(open(&dir).is_err());
    fs::remove_dir(dir.join("shard-0.seq.tmp")).expect("removed");
    open(&dir).expect("opens").close().expect("closed");
}

/// After a kill a shard has its active segment and one created ahead; any before those was filled.
#[test]
fn a_segment_that_was_written_to_and_came_back_empty_is_told() {
    let started = Preamble::encode(1, 1, BLOCK as u32, format::CODEC_NONE);
    let mut headless = vec![0; 2 * format::PREAMBLE_SIZE as usize];
    headless[format::PREAMBLE_SIZE as usize] = 1;
    let preamble = |bytes: &[u8]| {
        let mut file = bytes.to_vec();
        file.resize(2 * BLOCK as usize, 0);
        file
    };
    for (case, files, told) in [
        ("idle", vec![("1.flux", &started[..]), ("2.flux", b"")], vec![]),
        ("new", vec![("1.flux", b"")], vec![]),
        ("lost", vec![("1.flux", b""), ("2.flux", b"")], vec!["shard-0-1-1.flux"]),
        (
            "rotated",
            vec![("1.flux", &started[..]), ("2.flux", b""), ("3.flux", b"")],
            vec!["shard-0-1-1.flux", "shard-0-1-2.flux"],
        ),
        (
            "filled",
            vec![("1.flux", &started[..]), ("2-1-1.r7f", &started[..])],
            vec!["shard-0-1-1.flux"],
        ),
        (
            "filled, the next one's preamble lost",
            vec![("1.flux", &started[..]), ("2.flux", &headless[..])],
            vec!["shard-0-1-1.flux"],
        ),
        (
            "filled, all of the next one lost",
            vec![("1.flux", &started[..]), ("2-1-1.r7f", b"")],
            vec!["shard-0-1-1.flux"],
        ),
        (
            "sealed-next",
            vec![("1.flux", b""), ("2-1-1.r7f", &started[..])],
            vec!["shard-0-1-1.flux"],
        ),
    ] {
        let dir = temp_dir(&format!("came-back-empty-{case}"));
        // Another shard's numbers say nothing
        fs::write(dir.join("shard-1-1-9.flux"), preamble(b"")).expect("written");
        for (name, bytes) in files {
            fs::write(dir.join(format!("shard-0-1-{name}")), preamble(bytes)).expect("written");
        }
        let events = recovery::recover(&dir).expect("recovered");
        // What is set aside is told as well
        let events: Vec<Event> = events
            .into_iter()
            .filter(|e| !matches!(e, Event::Quarantined { .. }))
            .collect();
        let expected: Vec<Event> = told
            .into_iter()
            .map(|segment| Event::CameBackEmpty {
                segment: segment.to_owned(),
            })
            .collect();
        assert_eq!(events, expected, "{case}");
        assert_eq!(
            fs::read_dir(&dir)
                .expect("listed")
                .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".flux"))
                .count(),
            0
        );
    }
}
