# The journal's invariants

**Status:** current. Four rules hold the journal together. A change to writing, reading, recovery,
checkpoints or deletion touches one of them: find it here, and extend its tests. How each was learned
is in [`history/journal-invariants.md`](history/journal-invariants.md).

The gateway writes and the tailer reads, in processes of their own and often in containers of their
own. They share a directory and nothing else. So each rule has to hold through files alone: what is
written, in what order, and what a file is called.

Tests are named by their function, in `rust/crates/r7-journal/tests`, `rust/crates/r7-tailer/tests` and
`rust/crates/r7-server`.

## 1. The magic is the commit

A writer writes an entry in full and its magic last (`journal-format.md` §5.1). A zero where a magic
belongs means there is no entry yet, whether the segment ends there or the writer is in the middle of
one. A reader never has to guess between "not yet" and "never", and a magic with something unreadable
after it is damage.

The same goes for everything larger. An entry split over blocks is committed by the magic of its first
fragment, a compressed batch by one magic, and a segment by the magic of its seal.

It rests on two things: a segment is all zeros when it is made, and it is never used again.

*Checked by* `an_entry_not_yet_committed_in_an_active_segment_is_read_when_it_is`,
`recovery_seals_at_the_last_valid_entry_and_counts_only_content_as_discarded`,
`nothing_is_lost_or_repeated_while_writer_and_tailer_run_at_once`,
`small_entries_share_a_batch_until_the_stage_fills` and
`recovery_keeps_the_seal_of_a_segment_sealed_before_its_rename`.

## 2. A checkpoint means that everything up to it was delivered

**Never stop without moving on or proving there is no more.** A reader that stops at bytes it looked at,
without a report and without moving past them, reads the same bytes forever and nobody hears of it.
Every way out of the loop counts, its condition included. An active segment is the exception: the
writer may still fill in the rest.

What a reader gives up on, it has to count. A segment whose sequence goes back is left there, reported,
and never deleted for having been read.

**Never move on without delivering.** An entry nobody can decode is skipped and reported. One that the
output refuses is not: the reader goes back to its start and offers it again. The offset and the
expected sequence are one checkpoint and move together.

An exchange that waits for its output has nothing more to come and no time limit. It is therefore kept
apart from the open ones, where the age limit would drop it and the next try would find nothing.

**A restart is a reader too.** An exchange is in memory until its end is read, and by then the
checkpoint is past its first entries. So the checkpoint file also says where the oldest open exchange
began and which were open, and the next run reads those again. Delivery is at least once.

**A batch can be stopped in the middle of.** The checkpoint is then the batch's offset and the sequence
to go on from.

**A body follows its request.** A reader discards a body of an exchange it has not seen, so the writer
journals the client's request first, whatever level it is at.

*Checked by* `a_sealed_segment_cut_short_inside_a_fragment_header_reports_the_suffix`,
`a_segment_cut_inside_an_entry_is_reported_once_and_never_read_again`,
`a_hole_at_the_start_of_a_segment_and_one_larger_than_a_block_are_crossed`,
`a_sequence_that_goes_back_ends_the_segment_which_is_kept_and_not_read_again`,
`a_refused_exchange_is_offered_again_whole_and_nothing_after_it_is_read_until_then`,
`exchanges_are_given_up_on_by_age_and_by_number_but_not_while_refused`,
`an_exchange_open_at_a_kill_is_completed_by_the_next_run`,
`an_exchange_open_in_a_batch_being_written_is_completed_by_the_next_run`,
`a_refused_exchange_survives_a_restart`,
`a_stop_before_open_exchanges_are_read_again_keeps_them_for_the_next_run`,
`a_checkpoint_that_names_the_later_of_two_exchanges_in_a_batch_completes_both` and
`a_response_body_is_never_journaled_ahead_of_its_client_request`.

## 3. A number is used once, and a gap shows

**Segments** are numbered for each shard, and the tailer files its checkpoints under that number. Used
twice, a new segment would be taken for an old one: not read, or deleted unread. The highest number is
therefore kept in `shard-<id>.seq`, which outlives the segments. It is synced before the segment that
has the number exists. In a directory with neither, the shard starts at a random number above 2^40, as
a tailer may still have checkpoints from before it was emptied. The clock would not do, since it can
be set back.

**Entries** are numbered from 1 in each segment. That is what shows entries lost at the start of one,
where there is nothing before them to compare with.

**Order matters.** An exchange can begin in one segment and end in the next, so a shard's segments are
read by number. A file whose name has no number has no place in the order. The tailer sets it aside in
its own checkpoint, since the directory is not its to change, looks at it again later, and reads on.

*Checked by* `segments_are_never_numbered_twice`,
`a_number_counts_only_once_the_directory_is_synced`,
`an_emptied_directory_does_not_give_its_numbers_out_again`,
`a_journal_started_over_is_read_whatever_the_checkpoints_say`,
`entries_lost_at_the_start_or_the_end_of_a_segment_are_reported`,
`nothing_follows_the_highest_sequence_in_a_batch` and
`what_is_no_segment_this_tailer_reads_is_set_aside_once_and_left_in_place`.

## 4. Deleting takes proof

**No entries found is not proof.** A segment whose first entry is torn reads as empty, and may be the
only copy of the rest. Recovery deletes a file only when all of it is zeros. Anything else it cannot
read becomes `.corrupt`, and never replaces an earlier one of that name.

**A clean read is not proof either.** When recovery seals a segment short of entries it could not
place, the reader sees a healthy, short segment. The seal therefore carries the flag `RETAIN`. The
seal also says where the data ends, so a segment that has lost its end is not taken for one that was
read to it. The rule behind both: what one program decides about bytes that another cannot see has to
be in the file.

**The gateway deletes, by what tailers say.** A segment goes when every tailer listed finished it and
none needs it for an open exchange, or at its `ttl`.

**A missing checksum is not a zero.** Zero is a valid CRC32C, so an absent one has a value of its own
that no checksum can have. A body is compared whenever a checksum was recorded, whatever else is
missing.

**Only what the writer put there as a header is read as one.** After damage, a reader goes on at the next
block. It never looks for a magic, because a request can put one in its body.

*Checked by* `recovery_deletes_what_was_never_written_and_quarantines_what_it_cannot_read`,
`quarantine_never_replaces_an_earlier_quarantined_copy`,
`a_regression_stops_recovery_and_marks_the_segment_retain`,
`a_segment_recovery_cut_short_of_readable_entries_is_never_finished`,
`a_segment_shortened_behind_its_checkpoint_is_not_taken_for_read`,
`a_segment_holding_the_start_of_an_open_exchange_is_kept`,
`without_a_ttl_only_what_every_tailer_finished_is_deleted`,
`a_sealed_segment_reports_damage_at_its_end_and_against_its_seal`,
`without_a_base_the_whole_set_is_written_and_absent_checksums_read_as_absent`,
`a_recorded_checksum_is_compared_with_the_body_read_whatever_else_is_missing`,
`a_fragment_forged_inside_a_payload_is_never_read_as_framing` and
`bytes_that_cannot_be_read_stop_the_reading_and_are_not_damage`.

## When a fix touches these

- A rule that keeps something and a rule that disposes of it will meet. Find the other one, and make
  sure they cannot both apply.
- Fix every branch that ends the same way, not only the one that was reported.
- Before a report is silenced, know what it was for.
- Count after a delivery, never before. A refused one is offered again.
- When a test and the code disagree, look at the code first.

## What it costs

- A power loss can take entries. The numbers show that, and do not prevent it.
- Damage costs the rest of its 32 KB block.
- Damage in an active segment holds the tailer there until the segment is sealed. The writer may
  still be at work, and skipping would lose what it writes.
- An output that refuses the same exchange forever holds that segment forever. It is in the log at each
  try, and it needs a person.
