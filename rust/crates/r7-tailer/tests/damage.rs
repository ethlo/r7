//! What the tailer makes of damaged segments and of consumers that refuse, as Java's
//! `JournalIntegrityTest` has it.

mod common;

use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use common::*;
use r7_journal::events::Checksum;
use r7_journal::format;
use r7_journal::progress::{Checkpoints, FILE_NAME, Progress};
use r7_tailer::reassembly::ReassemblyOptions;
use r7_tailer::tailer::Stop;
use serde_json::{Value, json};

/// Where one entry of an uncompressed segment is.
#[derive(Clone, Copy, Debug)]
struct Place {
    start: u64,
    end: u64,
    sequence: u32,
}

/// `count` whole exchanges of four entries each in one sealed, uncompressed segment.
fn sealed(dir: &Path, count: usize) -> (PathBuf, Vec<Place>) {
    let journal = journal(dir, 0);
    for n in 0..count {
        let id = format!("req-{n}");
        request(&journal, &id);
        body(&journal, &id, &"b".repeat(100));
        body(&journal, &id, &"c".repeat(100));
        end(&journal, &id);
    }
    journal.close().expect("closed");
    let [segment] = segments(dir, ".r7f").try_into().expect("one segment");
    let places = places(&segment);
    assert_eq!(places.len(), count * 4);
    (segment, places)
}

fn places(segment: &Path) -> Vec<Place> {
    let read = r7_journal::read_segment(segment).expect("read");
    let place = |r: &r7_journal::Record| Place {
        start: r.start,
        end: r.end,
        sequence: r.entries[0].sequence,
    };
    read.records.iter().map(place).collect()
}

fn overwrite(file: &Path, at: u64, bytes: &[u8]) {
    let file = std::fs::OpenOptions::new().write(true).open(file).expect("opened");
    file.write_all_at(bytes, at).expect("written");
}

fn truncate(file: &Path, length: u64) {
    let file = std::fs::OpenOptions::new().write(true).open(file).expect("opened");
    file.set_len(length).expect("cut");
}

/// Gives the entry at `place` another sequence, in a fragment that is otherwise valid.
fn renumber(segment: &Path, place: Place, sequence: u32) {
    let mut fragment = std::fs::read(segment).expect("read")[place.start as usize..place.end as usize].to_vec();
    let data = format::FRAGMENT_HEADER_SIZE as usize;
    fragment[data..data + 4].copy_from_slice(&sequence.to_be_bytes());
    let crc = format::fragment_crc(&fragment[..data], &fragment[data..]);
    fragment[12..16].copy_from_slice(&crc.to_be_bytes());
    overwrite(segment, place.start, &fragment);
}

/// `segment` as it was while it was written: no seal, its active name, its full size.
fn unsealed(segment: &Path) -> PathBuf {
    let mut bytes = std::fs::read(segment).expect("read");
    bytes.resize(SEGMENT_SIZE as usize, 0);
    bytes[format::OFF_SEAL_MAGIC as usize..format::OFF_BLOCK_SIZE as usize].fill(0);
    let name = segment.file_name().unwrap().to_string_lossy().into_owned();
    let stem: Vec<&str> = name.split('-').take(4).collect();
    let active = segment.with_file_name(format!("{}.flux", stem.join("-")));
    std::fs::remove_file(segment).expect("removed");
    std::fs::write(&active, bytes).expect("written");
    active
}

fn missing(told: &Told) -> i64 {
    told.of("entries_missing", "missing")
        .iter()
        .filter_map(Value::as_i64)
        .sum()
}

/// How many entries are lost with the rest of the block that `victim` starts in: reading resumes
/// at the next boundary an entry starts at.
fn lost_with(places: &[Place], victim: Place) -> i64 {
    let boundary = format::next_boundary(victim.start, u64::from(format::DEFAULT_BLOCK_SIZE));
    let next = places.iter().find(|p| p.start >= boundary).expect("a later block");
    i64::from(next.sequence - victim.sequence)
}

#[test]
fn a_hole_and_rubbish_in_a_sealed_segment_are_missing_entries_and_what_follows_is_read() {
    for (name, filler) in [("rubbish", 0xFF), ("zeroes", 0)] {
        let dir = TempDir::new(name);
        let (segment, places) = sealed(&dir, 200);
        let victim = places[places.len() / 2];
        overwrite(
            &segment,
            victim.start,
            &vec![filler; (victim.end - victim.start) as usize],
        );
        let told = one_tick(&dir);
        let told = told.borrow();
        assert_eq!(missing(&told), lost_with(&places, victim), "{name}");
        assert_eq!(told.of("corrupt_region", "offset"), [json!(victim.start)], "{name}");
        assert_eq!(told.delivered().last(), Some(&"req-199"), "{name}");
    }
}

#[test]
fn a_hole_at_the_start_of_a_segment_and_one_larger_than_a_block_are_crossed() {
    for (name, from, length) in [("start", 0, 400), ("large", 260, 40 * 1024)] {
        let dir = TempDir::new(name);
        let (segment, places) = sealed(&dir, 200);
        overwrite(&segment, places[from].start, &vec![0; length]);
        let told = one_tick(&dir);
        let told = told.borrow();
        assert!(missing(&told) > 0, "{name}");
        assert_eq!(
            told.of("corrupt_region", "offset").len(),
            1,
            "one loss, reported once: {name}"
        );
        assert_eq!(told.delivered().last(), Some(&"req-199"), "{name}");
        assert_eq!(told.delivered().contains(&"req-0"), from > 0, "{name}");
    }
}

#[test]
fn entries_lost_at_the_start_or_the_end_of_a_segment_are_reported() {
    let dir = TempDir::new("lost-start");
    let (segment, places) = sealed(&dir, 1);
    renumber(&segment, places[0], 5);
    let told = one_tick(&dir);
    assert_eq!(missing(&told.borrow()), 4, "a new segment begins at 1");
    assert_eq!(told.borrow().of("sequence_regression", "found_sequence"), [json!(2)]);

    let dir = TempDir::new("lost-end");
    let (segment, places) = sealed(&dir, 6);
    truncate(&segment, places[places.len() - 3].start);
    assert_eq!(
        missing(&one_tick(&dir).borrow()),
        3,
        "only the seal record can see this"
    );
}

#[test]
fn exchanges_open_on_either_side_of_damage_are_completed_by_the_next_run() {
    let dir = TempDir::new("open-around-damage");
    let first = journal(&dir, 0);
    request(&first, "before");
    request(&first, "damaged");
    // Reading resumes at the next block
    for _ in 0..20 {
        body(&first, "damaged", &"d".repeat(3000));
    }
    request(&first, "after");
    first.close().expect("closed");
    let [segment] = segments(&dir, ".r7f").try_into().expect("one segment");
    let hole = places(&segment)[1];
    overwrite(&segment, hole.start, &vec![0; (hole.end - hole.start) as usize]);
    assert!(one_tick(&dir).borrow().delivered().is_empty());

    let second = journal(&dir, 0);
    end(&second, "before");
    end(&second, "after");
    second.close().expect("closed");
    let told = one_tick(&dir);
    assert_eq!(told.borrow().delivered(), ["before", "after"]);
    assert!(told.borrow().incomplete.is_empty() && told.borrow().integrity.is_empty());
}

#[test]
fn a_segment_cut_inside_an_entry_is_reported_once_and_never_read_again() {
    for (name, kept) in [("mid-entry", 60), ("mid-header", 4)] {
        let dir = TempDir::new(name);
        let (segment, places) = sealed(&dir, 5);
        truncate(&segment, places[places.len() - 1].start + kept);
        let told = one_tick(&dir);
        assert_eq!(
            told.borrow().delivered(),
            ["req-0", "req-1", "req-2", "req-3"],
            "{name}"
        );
        assert!(!told.borrow().of("corrupt_region", "offset").is_empty(), "{name}");
        assert_eq!(missing(&told.borrow()), 1, "{name}");
        let again = one_tick(&dir);
        assert!(
            again.borrow().integrity.is_empty(),
            "{name}: {:?}",
            again.borrow().integrity
        );
    }
}

#[test]
fn a_segment_shortened_behind_its_checkpoint_is_not_taken_for_read() {
    let dir = TempDir::new("shrunk");
    let (segment, places) = sealed(&dir, 6);
    let cut = places[places.len() / 2];
    truncate(&segment, cut.start);
    let mut checkpoints = Checkpoints::default();
    let read = Progress::Reading {
        offset: places[places.len() - 1].start,
        next_sequence: cut.sequence.into(),
    };
    checkpoints.shards.entry(0).or_default().segments.insert(1, read);
    std::fs::write(dir.join(FILE_NAME), checkpoints.to_json()).expect("written");
    let told = one_tick(&dir);
    let told = told.borrow();
    assert_eq!(missing(&told), 12);
    assert_eq!(
        told.of("corrupt_region", "reason"),
        [json!("declared data end lies outside the file")]
    );
}

#[test]
fn a_sequence_that_goes_back_ends_the_segment_which_is_kept_and_not_read_again() {
    let dir = TempDir::new("regression");
    let (segment, places) = sealed(&dir, 6);
    let victim = places[places.len() / 2];
    renumber(&segment, victim, 1);
    let told = one_tick(&dir);
    {
        let told = told.borrow();
        assert_eq!(told.delivered(), ["req-0", "req-1", "req-2"]);
        assert_eq!(told.of("sequence_regression", "found_sequence"), [json!(1)]);
        assert_eq!(
            told.of("corrupt_region", "reason"),
            [json!("abandoned after a sequence regression")]
        );
    }
    let saved = Checkpoints::read(&dir).expect("valid");
    assert_eq!(saved.shards[&0].segments[&1], Progress::Undelivered {}, "held back");

    // It holds the shard's next segment up no longer than it takes to say so
    let journal = journal(&dir, 0);
    whole(&journal, "next");
    journal.close().expect("closed");
    let again = one_tick(&dir);
    assert_eq!(again.borrow().delivered(), ["next"]);
    assert!(again.borrow().integrity.is_empty());
}

#[test]
fn a_segment_recovery_cut_short_of_readable_entries_is_never_finished() {
    let dir = TempDir::new("retained");
    let (segment, places) = sealed(&dir, 6);
    renumber(&segment, places[places.len() / 2], 1);
    unsealed(&segment);
    r7_journal::recovery::recover(&dir).expect("recovered");
    let told = one_tick(&dir);
    assert_eq!(told.borrow().delivered(), ["req-0", "req-1", "req-2"]);
    assert!(told.borrow().integrity.is_empty(), "nothing the tailer reads is wrong");
    let saved = Checkpoints::read(&dir).expect("valid");
    assert_eq!(saved.shards[&0].segments[&1], Progress::Undelivered {});
    assert!(one_tick(&dir).borrow().delivered().is_empty());
}

#[test]
fn an_entry_not_yet_committed_in_an_active_segment_is_read_when_it_is() {
    let dir = TempDir::new("frontier");
    let (segment, places) = sealed(&dir, 6);
    let last = places[places.len() - 1];
    let active = unsealed(&segment);
    let magic = std::fs::read(&active).expect("read")[last.start as usize..last.start as usize + 4].to_vec();
    overwrite(&active, last.start, &[0; 4]);

    let (mut tailer, told) = tailer(&dir);
    tailer.tick().expect("a tick");
    assert_eq!(told.borrow().exchanges.len(), 5);
    tailer.tick().expect("a tick");
    overwrite(&active, last.start, &magic);
    tailer.tick().expect("a tick");
    assert_eq!(told.borrow().exchanges.len(), 6);
    assert!(told.borrow().integrity.is_empty());
}

#[test]
fn damage_in_an_active_segment_waits_for_its_seal_and_is_told_once() {
    let dir = TempDir::new("active-damage");
    let (segment, places) = sealed(&dir, 6);
    let victim = places[10];
    let active = unsealed(&segment);
    overwrite(&active, victim.start + 40, &[0xFF; 4]);
    let (mut tailer, told) = tailer(&dir);
    for _ in 0..3 {
        tailer.tick().expect("a tick");
    }
    assert_eq!(told.borrow().delivered(), ["req-0", "req-1"]);
    assert_eq!(
        told.borrow().of("damaged_while_written", "offset"),
        [json!(victim.start)]
    );
    assert_eq!(told.borrow().integrity.len(), 1);
}

#[test]
fn what_is_no_segment_this_tailer_reads_is_set_aside_once_and_left_in_place() {
    let dir = TempDir::new("quarantine");
    let (good, _) = sealed(&dir, 3);
    let mut newer = std::fs::read(&good).expect("read");
    newer[5] = 99;
    // Before the good one in its shard, which it must not hold up
    let unreadable = dir.join("shard-0-1700000000000-0-1-2.r7f");
    std::fs::write(&unreadable, &newer).expect("written");
    let unnamed = dir.join("restored.r7f");
    std::fs::copy(&good, &unnamed).expect("copied");
    let backup = "backup-0-1700000000000-1-1-2.r7f";
    std::fs::copy(&good, dir.join(backup)).expect("copied");
    // The writer's next segment, not begun, and somebody else's file
    std::fs::write(dir.join("shard-1-1700000000000-1.flux"), [0; 2048]).expect("written");
    std::fs::write(dir.join("shard-0-1700000000000-1-1-2.r7f.zst"), [b'Q'; 512]).expect("written");

    let (mut tailer, told) = tailer(&dir);
    tailer.tick().expect("a tick");
    tailer.tick().expect("a tick");
    let mut set_aside = told.borrow().of("segment_quarantined", "segment");
    set_aside.sort_by_key(ToString::to_string);
    assert_eq!(
        set_aside,
        [
            json!(backup),
            json!("restored.r7f"),
            json!("shard-0-1700000000000-0-1-2.r7f")
        ]
    );
    assert_eq!(told.borrow().delivered(), ["req-0", "req-1", "req-2"]);
    assert_eq!(std::fs::read(&unreadable).expect("read"), newer);
    assert!(unnamed.exists());
    drop(tailer);

    // Remembered across a restart, and read once it can be
    assert!(one_tick(&dir).borrow().integrity.is_empty());
    std::fs::rename(&good, &unreadable).expect("moved");
    assert_eq!(one_tick(&dir).borrow().delivered(), ["req-0", "req-1", "req-2"]);
}

#[test]
fn a_recorded_checksum_is_compared_with_the_body_read_whatever_else_is_missing() {
    for (name, start, piece, recorded) in [
        ("altered", true, Some("the original body"), 0x0BAD_C0DE),
        ("absent body", true, None, 0x1234_5678),
        ("zero", true, None, 0),
        ("all ones", true, Some("not the body of that checksum"), u32::MAX),
        ("no start event", false, Some("the stored body"), 0x0BAD_C0DE),
    ] {
        let dir = TempDir::new("checksum");
        let journal = journal(&dir, 1);
        if start {
            request(&journal, "a");
        } else {
            let headers: Vec<(&str, &str)> = Vec::new();
            journal
                .upstream_response(
                    r7_journal::events::Level::Full,
                    "a",
                    200,
                    b"HTTP/1.1 200 OK",
                    &headers,
                    true,
                )
                .expect("journaled");
        }
        if let Some(piece) = piece {
            body(&journal, "a", piece);
        }
        end_with(&journal, "a", Checksum::Recorded(recorded));
        journal.close().expect("closed");
        let told = one_tick(&dir);
        assert_eq!(
            told.borrow().of("checksum_mismatch", "kind"),
            [json!("REQUEST")],
            "{name}"
        );
        assert_eq!(told.borrow().exchanges.len(), usize::from(start), "{name}");
        assert_eq!(
            told.borrow().of("incomplete_end", "reason").len(),
            usize::from(!start),
            "{name}"
        );
    }
}

#[test]
fn a_refused_exchange_is_offered_again_whole_and_nothing_after_it_is_read_until_then() {
    let dir = TempDir::new("refused");
    let first = journal(&dir, 1);
    whole(&first, "before");
    request(&first, "refused");
    body(&first, "refused", "payload");
    end(&first, "refused");
    request(&first, "across");
    first.close().expect("closed");
    let second = journal(&dir, 1);
    end(&second, "across");
    second.close().expect("closed");

    let (mut tailer, told) = tailer(&dir);
    told.borrow_mut().refuse.push("refused".into());
    for stalls in 1..=2 {
        assert!(tailer.tick().expect("a tick").stalled);
        assert_eq!(told.borrow().delivered(), ["before"]);
        assert_eq!(told.borrow().stalls, stalls);
        assert!(told.borrow().incomplete.is_empty(), "{:?}", told.borrow().incomplete);
    }
    told.borrow_mut().refuse.clear();
    assert!(!tailer.tick().expect("a tick").stalled);
    let told = told.borrow();
    assert_eq!(told.delivered(), ["before", "refused", "across"]);
    assert_eq!(told.exchanges[1].request_body.fragments, [b"payload"]);
    assert!(told.incomplete.is_empty() && told.integrity.is_empty());
}

#[test]
fn a_refused_report_of_a_mismatch_does_not_lose_the_exchange() {
    let dir = TempDir::new("refused-mismatch");
    let journal = journal(&dir, 0);
    request(&journal, "a");
    body(&journal, "a", "payload");
    end_with(&journal, "a", Checksum::Recorded(1));
    journal.close().expect("closed");
    let (mut tailer, told) = tailer(&dir);
    told.borrow_mut().refuse_mismatches = true;
    tailer.tick().expect("a tick");
    assert!(told.borrow().exchanges.is_empty());
    told.borrow_mut().refuse_mismatches = false;
    tailer.tick().expect("a tick");
    let told = told.borrow();
    assert_eq!(told.exchanges[0].request_body.fragments, [b"payload"]);
    assert_eq!(told.of("checksum_mismatch", "observed").len(), 1);
}

#[test]
fn exchanges_are_given_up_on_by_age_and_by_number_but_not_while_refused() {
    let dir = TempDir::new("given-up");
    let journal = journal(&dir, 0);
    whole(&journal, "refused");
    request(&journal, "endless");
    let short = ReassemblyOptions {
        max_age: std::time::Duration::from_nanos(1),
        ..options()
    };
    let (mut tailer, told) = tailer_with(&dir, short, Stop::default());
    told.borrow_mut().refuse.push("refused".into());
    tailer.tick().expect("a tick");
    tailer.tick().expect("a tick");
    assert!(
        told.borrow().incomplete.is_empty(),
        "held for the consumer, not too old"
    );
    told.borrow_mut().refuse.clear();
    tailer.tick().expect("a tick");
    assert_eq!(told.borrow().delivered(), ["refused"]);
    assert_eq!(told.borrow().of("abandoned", "reason"), [json!("TIMED_OUT")]);
    drop(tailer);
    std::fs::remove_file(dir.join(FILE_NAME)).expect("removed");

    whole(&journal, "last");
    let one = ReassemblyOptions {
        max_in_flight: 1,
        ..options()
    };
    let (mut tailer, told) = tailer_with(&dir, one, Stop::default());
    tailer.tick().expect("a tick");
    assert_eq!(told.borrow().delivered(), ["refused", "last"]);
    assert_eq!(told.borrow().of("abandoned", "request_id"), [json!("endless")]);
    assert_eq!(told.borrow().of("abandoned", "reason"), [json!("CAPACITY_EVICTED")]);
}

#[test]
fn headers_that_cannot_be_rebuilt_are_unknown_not_wrong() {
    let dir = TempDir::new("delta");
    let journal = journal(&dir, 0);
    let received: Vec<(&str, &str)> = vec![("Host", "api.example.com"), ("Accept", "*/*")];
    let level = r7_journal::events::Level::Headers;
    // Without the client request the delta says nothing
    journal
        .upstream_request(level, "a", b"GET / HTTP/1.1", &received, Some(&received))
        .expect("journaled");
    end(&journal, "a");
    journal.close().expect("closed");
    let told = one_tick(&dir);
    let told = told.borrow();
    assert_eq!(told.of("incomplete_end", "reason"), [json!("NO_START_EVENT")]);
    assert_eq!(told.of("delta_unreconstructable", "part"), [json!("upstream request")]);
}
