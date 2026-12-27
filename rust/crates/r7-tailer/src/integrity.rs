//! What a tailer finds wrong with the journal itself.

use crate::exchange::Refusal;

/// Told about damage and loss, apart from the exchanges. Sequences are the entries' numbers in
/// their segment, from 1.
pub trait Integrity {
    fn entries_missing(&mut self, _segment: &str, _offset: u64, _expected: i64, _found: i64) {}
    fn corrupt_region(&mut self, _segment: &str, _offset: u64, _bytes_skipped: u64, _reason: &str) {}
    /// A segment whose sequence went backwards is not read further.
    fn sequence_regression(&mut self, _segment: &str, _offset: u64, _expected: i64, _found: i64) {}
    /// The headers of one head of an exchange are given as a difference from ones not known.
    fn delta_unreconstructable(&mut self, _request_id: &str, _part: &str, _reason: &str) {}
    /// A file that cannot be read as a segment at all; it is left in place.
    fn segment_quarantined(&mut self, _segment: &str, _reason: &str) {}
    /// A consumer refused an entry, which is offered again.
    fn delivery_stalled(&mut self, _segment: &str, _offset: u64, _sequence: i64, _cause: &Refusal) {}
    /// Damage in a segment that is still being written: it is reported once the segment is sealed.
    fn damaged_while_written(&mut self, _segment: &str, _offset: u64, _problem: &str) {}
}

/// Tells nobody.
pub struct Silent;

impl Integrity for Silent {}

/// Writes each finding to standard error; standard output may be carrying the JSON lines.
pub struct Logged;

impl Integrity for Logged {
    fn entries_missing(&mut self, segment: &str, offset: u64, expected: i64, found: i64) {
        let missing = found - expected;
        tracing::warn!(
            "Journal '{segment}' is missing {missing} {} at offset {offset} (expected sequence {expected}, found {found})",
            if missing == 1 { "entry" } else { "entries" }
        );
    }

    fn corrupt_region(&mut self, segment: &str, offset: u64, bytes_skipped: u64, reason: &str) {
        tracing::error!(
            "Journal '{segment}' has a corrupt region at offset {offset} ({bytes_skipped} bytes skipped): {reason}"
        );
    }

    fn sequence_regression(&mut self, segment: &str, offset: u64, expected: i64, found: i64) {
        tracing::warn!(
            "Journal '{segment}' has a sequence regression at offset {offset} (expected {expected}, found {found})"
        );
    }

    fn delta_unreconstructable(&mut self, request_id: &str, part: &str, reason: &str) {
        tracing::warn!("Could not reconstruct {part} headers for request '{request_id}': {reason}");
    }

    fn segment_quarantined(&mut self, segment: &str, reason: &str) {
        tracing::warn!("Journal segment '{segment}' is left in place and not read: {reason}");
    }

    fn delivery_stalled(&mut self, segment: &str, offset: u64, sequence: i64, cause: &Refusal) {
        tracing::warn!(
            "Delivery stalled on journal '{segment}' at offset {offset} (sequence {sequence}); will retry: {cause}"
        );
    }

    fn damaged_while_written(&mut self, segment: &str, offset: u64, problem: &str) {
        tracing::warn!(
            "Damaged entry at offset {offset} in active segment {segment} ({problem}); left until the segment is sealed"
        );
    }
}
