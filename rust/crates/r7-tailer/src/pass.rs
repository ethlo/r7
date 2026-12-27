//! One pass over a segment: from where reading got to, to the end of what is there, handing each
//! event on and accounting for whatever is not an event (FORMAT.md §6).

use std::io;

use r7_journal::format::{self, PREAMBLE_SIZE};
use r7_journal::reader::{Fragments, Read, Source};

use crate::event::{self, Event};
use crate::exchange::Refusal;
use crate::integrity::Integrity;

/// Where a pass starts and stops, and what it may assume.
pub struct Pass<'a> {
    pub segment: &'a str,
    pub from: u64,
    /// The sequence of the next entry, when it is known.
    pub expected: Option<i64>,
    /// Stop before this sequence.
    pub until: Option<i64>,
    /// Still being written: reading stops at the first thing that is not an entry, for the next
    /// pass to look at again. Otherwise the segment is final and read to its limit.
    pub active: bool,
    /// Asked between records: a pass over a backlog can take long.
    pub interrupted: &'a dyn Fn() -> bool,
}

/// What became of a pass.
#[derive(Debug, Default)]
pub struct Passed {
    /// Where the next pass starts; the limit when the segment was read to its end.
    pub position: u64,
    /// The sequence after the last entry read, if one was.
    pub next_sequence: Option<i64>,
    pub missing: u64,
    pub corrupt: u64,
    /// Readable bytes given up on after a sequence regression.
    pub undelivered: u64,
    /// The consumer refused an entry, which `position` is at.
    pub stalled: bool,
    /// Something in an active segment is not an entry and not unwritten either, at this offset.
    pub damaged: Option<(u64, String)>,
    /// The read that failed, which stopped the pass. Nothing is concluded from it.
    pub failure: Option<io::Error>,
}

/// Takes the events of a pass, each with the offset of the record it is in and its sequence.
pub trait EventSink {
    fn event(
        &mut self,
        integrity: &mut dyn Integrity,
        offset: u64,
        sequence: i64,
        event: Event<'_>,
    ) -> Result<(), Refusal>;
}

/// Reads on until the end, a refusal, or a stop.
pub fn read<S: Source + ?Sized>(
    fragments: &Fragments<'_, S>,
    pass: &Pass<'_>,
    integrity: &mut dyn Integrity,
    sink: &mut dyn EventSink,
) -> Passed {
    let segment = pass.segment;
    let limit = fragments.limit();
    let mut passed = Passed {
        position: pass.from.max(PREAMBLE_SIZE),
        ..Passed::default()
    };
    let mut expected = pass.expected;
    // Resynchronising can take several steps, a hole and then the tail of the entry it cut, and
    // they are one loss: reported as one when the next entry is found or the data ends.
    let mut damage: Option<(u64, String)> = None;
    let mut first_record = true;
    'records: loop {
        let start = passed.position;
        if (pass.interrupted)() {
            break;
        }
        let read = fragments.read(start);
        if fragments.has_failed() {
            break;
        }
        let record = match read {
            Read::Record(record) => record,
            Read::Damaged { at, problem } if pass.active => {
                passed.damaged = Some((at, problem));
                return passed;
            }
            // The write frontier: nothing committed here yet
            _ if pass.active => return passed,
            Read::End => {
                // Padding aside, a writer never ends a segment with bytes that cannot hold a fragment
                if format::entry_start(start, fragments.block()) < limit {
                    damage.get_or_insert_with(|| (start, "truncated entry at the end of a sealed segment".into()));
                }
                passed.position = limit;
                break;
            }
            // Inside the declared data a zero is a page that never reached the device. Stopping
            // would make the loss silent; the entries after it are there.
            Read::Unwritten { at } => {
                damage.get_or_insert_with(|| (start, "unwritten region in a sealed segment".into()));
                passed.position = fragments.resync(at);
                continue;
            }
            Read::Damaged { at, problem } => {
                damage.get_or_insert((start, problem));
                passed.position = fragments.resync(at);
                continue;
            }
        };
        if let Some((offset, reason)) = damage.take() {
            passed.corrupt += 1;
            integrity.corrupt_region(segment, offset, record.start - offset, &reason);
        }
        // A checkpoint inside a batch is the batch's offset and the sequence to deliver next, so
        // its first entries were delivered already. Only in the first record, and only when the
        // expectation lies in it: anywhere else a lower sequence is a regression.
        let signed = |sequence: u32| i64::from(sequence as i32);
        let first = signed(record.entries[0].sequence);
        let last = signed(record.entries[record.entries.len() - 1].sequence);
        let skip_below = expected.filter(|&e| first_record && last > first && first < e && e <= last + 1);
        first_record = false;
        for entry in &record.entries {
            let sequence = signed(entry.sequence);
            if skip_below.is_some_and(|below| sequence < below) {
                continue;
            }
            if pass.until.is_some_and(|until| sequence >= until) {
                break 'records;
            }
            if let Some(expected) = expected
                && sequence != expected
            {
                if sequence < expected {
                    // Reading on would replay entries twice or out of order, into exchanges that
                    // never happened
                    integrity.sequence_regression(segment, start, expected, sequence);
                    if !pass.active {
                        // The segment will not change, so the rest is accounted for and passed
                        // over rather than reported on every pass
                        let abandoned = limit - start;
                        passed.undelivered += abandoned;
                        passed.corrupt += 1;
                        integrity.corrupt_region(segment, start, abandoned, "abandoned after a sequence regression");
                        passed.position = limit;
                    }
                    break 'records;
                }
                passed.missing += (sequence - expected) as u64;
                integrity.entries_missing(segment, start, expected, sequence);
            }
            match event::decode(entry) {
                Ok(None) => {}
                Ok(Some(event)) => {
                    if let Err(refusal) = sink.event(integrity, start, sequence, event) {
                        // Reading stops here and offers the entry again: an audit log may stall,
                        // but it may not skip
                        integrity.delivery_stalled(segment, start, sequence, &refusal);
                        passed.stalled = true;
                        break 'records;
                    }
                }
                Err(problem) => {
                    // As the writer wrote it, but nothing this build can read: another attempt
                    // would do no better
                    passed.corrupt += 1;
                    integrity.corrupt_region(segment, start, 0, &format!("undecodable payload: {problem}"));
                }
            }
            // After the delivery: a refused entry is still the next one
            expected = Some(sequence + 1);
            passed.next_sequence = expected;
        }
        passed.position = record.end;
    }
    passed.failure = fragments.take_failure();
    if let Some((offset, reason)) = damage {
        if passed.failure.is_some() || passed.position < limit {
            // Stopped while looking for the end of the damage: the next pass finds all of it
            passed.position = offset;
        } else {
            passed.corrupt += 1;
            integrity.corrupt_region(segment, offset, limit - offset, &reason);
        }
    }
    passed
}
