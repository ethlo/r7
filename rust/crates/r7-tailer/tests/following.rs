//! Following a journal while it is written, across rotations and restarts.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use common::*;
use r7_journal::progress::{FILE_NAME, parse_properties};
use r7_tailer::tailer::Stop;
use serde_json::json;

/// Uncompressed, and in batches, where a checkpoint can lie inside one.
const LEVELS: [i32; 2] = [0, 1];

#[test]
fn each_exchange_is_delivered_by_the_tick_after_it_across_rotations() {
    for level in LEVELS {
        let dir = TempDir::new(&format!("steady-{level}"));
        let journal = journal(&dir, level);
        let (mut tailer, told) = tailer(&dir);
        let piece = (0..20_000)
            .map(|n| char::from(b'a' + (n * n % 26) as u8))
            .collect::<String>();
        let mut written = 0;
        while segments(&dir, ".r7f").len() < 4 {
            let id = format!("req-{written}");
            request(&journal, &id);
            body(&journal, &id, &piece);
            end(&journal, &id);
            journal.flush().expect("flushed");
            written += 1;
            tailer.tick().expect("a tick");
            assert_eq!(told.borrow().delivered().last(), Some(&id.as_str()));
            assert!(written < 100_000);
        }
        tailer.tick().expect("a tick");
        let told = told.borrow();
        assert_eq!(told.exchanges.len(), written);
        assert!(told.incomplete.is_empty() && told.integrity.is_empty());
    }
}

#[test]
fn a_commit_ends_the_wait_and_so_does_a_stop() {
    let dir = TempDir::new("wait");
    let journal = journal(&dir, 0);
    whole(&journal, "first");
    let stop = Stop::default();
    let (mut tailer, told) = tailer_with(&dir, options(), stop.clone());
    tailer.tick().expect("a tick");
    let long = Duration::from_secs(60);
    assert!(tailer.wait_for_news(long), "the counter was only found during the tick");
    tailer.tick().expect("a tick");
    assert!(!tailer.wait_for_news(Duration::from_millis(20)), "nothing new");

    let begun = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            whole(&journal, "second");
        });
        while told.borrow().exchanges.len() < 2 {
            assert!(tailer.wait_for_news(long));
            tailer.tick().expect("a tick");
        }
    });
    assert!(begun.elapsed() < Duration::from_secs(30));

    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            stop.stop();
        });
        while tailer.wait_for_news(long) {
            tailer.tick().expect("a tick");
        }
    });
    assert!(begun.elapsed() < Duration::from_secs(30));

    // A stop comes before what is committed since
    whole(&journal, "third");
    assert!(!tailer.wait_for_news(long));

    // Without a journal there is no counter to watch either
    let empty = TempDir::new("wait-empty");
    let (tailer, _) = common::tailer(&empty);
    let begun = Instant::now();
    assert!(!tailer.wait_for_news(Duration::from_millis(30)));
    assert!(begun.elapsed() >= Duration::from_millis(30));
}

#[test]
fn nothing_is_lost_or_repeated_while_writer_and_tailer_run_at_once() {
    for level in LEVELS {
        let dir = TempDir::new(&format!("race-{level}"));
        let journal = journal(&dir, level);
        let done = AtomicBool::new(false);
        let (mut tailer, told) = tailer(&dir);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for n in 0..3000 {
                    let id = format!("req-{n}");
                    request(&journal, &id);
                    body(&journal, &id, &format!("{n:>300}"));
                    end(&journal, &id);
                }
                journal.close().expect("closed");
                done.store(true, Ordering::Release);
            });
            while !done.load(Ordering::Acquire) {
                tailer.tick().expect("a tick");
                tailer.wait_for_news(Duration::from_millis(5));
            }
        });
        tailer.tick().expect("a tick");
        tailer.tick().expect("a tick");
        let told = told.borrow();
        assert!(
            told.incomplete.is_empty() && told.integrity.is_empty(),
            "{:?}",
            told.integrity
        );
        let ids: Vec<String> = (0..3000).map(|n| format!("req-{n}")).collect();
        assert_eq!(told.delivered(), ids);
    }
}

#[test]
fn an_exchange_open_at_a_kill_is_completed_by_the_next_run() {
    for level in LEVELS {
        let dir = TempDir::new(&format!("killed-{level}"));
        let first = journal(&dir, level);
        request(&first, "open");
        whole(&first, "done");
        body(&first, "open", "first-");
        first.close().expect("closed");
        assert_eq!(one_tick(&dir).borrow().delivered(), ["done"]);
        // Stopped twice more before it ends: what is owed stays owed
        let (mut tailer, _) = tailer(&dir);
        tailer.shutdown();
        assert!(one_tick(&dir).borrow().delivered().is_empty());

        let second = journal(&dir, level);
        body(&second, "open", "second");
        end(&second, "open");
        second.close().expect("closed");
        let told = one_tick(&dir);
        let told = told.borrow();
        assert_eq!(
            told.delivered(),
            ["open"],
            "and the finished one is not delivered again"
        );
        assert_eq!(told.exchanges[0].request_body.fragments.concat(), b"first-second");
        assert!(told.incomplete.is_empty() && told.integrity.is_empty());
        let saved = parse_properties(&std::fs::read(dir.join(FILE_NAME)).expect("read")).expect("valid");
        assert!(saved.keys().all(|k| !k.starts_with("open.")), "{saved:?}");
    }
}

#[test]
fn an_exchange_open_in_a_batch_being_written_is_completed_by_the_next_run() {
    for level in LEVELS {
        let dir = TempDir::new(&format!("mid-segment-{level}"));
        let journal = journal(&dir, level);
        whole(&journal, "zero");
        request(&journal, "open");
        body(&journal, "open", "first-");
        whole(&journal, "one");
        journal.flush().expect("flushed");
        assert_eq!(one_tick(&dir).borrow().delivered(), ["zero", "one"]);
        body(&journal, "open", "second");
        end(&journal, "open");
        journal.flush().expect("flushed");
        let told = one_tick(&dir);
        assert_eq!(told.borrow().delivered(), ["open"]);
        assert_eq!(
            told.borrow().exchanges[0].request_body.fragments.concat(),
            b"first-second"
        );
        assert!(told.borrow().integrity.is_empty());
    }
}

#[test]
fn a_refused_exchange_survives_a_restart() {
    for level in LEVELS {
        let dir = TempDir::new(&format!("refused-{level}"));
        let journal = journal(&dir, level);
        whole(&journal, "before");
        request(&journal, "refused");
        body(&journal, "refused", "payload");
        end(&journal, "refused");
        whole(&journal, "after");
        journal.close().expect("closed");
        let (mut tailer, told) = tailer(&dir);
        told.borrow_mut().refuse.push("refused".into());
        tailer.tick().expect("a tick");
        assert_eq!(told.borrow().delivered(), ["before"]);
        drop(tailer);

        let told = one_tick(&dir);
        assert_eq!(told.borrow().delivered(), ["refused", "after"]);
        assert_eq!(told.borrow().exchanges[0].request_body.fragments, [b"payload"]);
        assert!(told.borrow().incomplete.is_empty());
    }
}

#[test]
fn open_exchanges_that_cannot_be_read_again_yet_hold_up_their_shard() {
    for level in LEVELS {
        let dir = TempDir::new(&format!("unreadable-{level}"));
        for id in ["open", "later"] {
            let journal = journal(&dir, level);
            request(&journal, id);
            body(&journal, "open", id);
            journal.close().expect("closed");
        }
        assert!(one_tick(&dir).borrow().delivered().is_empty());
        let last = journal(&dir, level);
        end(&last, "later");
        end(&last, "open");
        last.close().expect("closed");

        // A directory in its place opens, and then every read of it fails. The first segment was
        // read again by then.
        let second = &segments(&dir, ".r7f")[1];
        let aside = dir.join("aside");
        std::fs::rename(second, &aside).expect("moved");
        std::fs::create_dir(second).expect("a directory");
        let (mut failing, told) = tailer(&dir);
        for _ in 0..2 {
            failing.tick().expect_err("unreadable");
        }
        failing.shutdown();
        assert!(told.borrow().delivered().is_empty() && told.borrow().incomplete.is_empty());

        std::fs::remove_dir(second).expect("removed");
        std::fs::rename(&aside, second).expect("moved back");
        for told in [one_tick(&dir), {
            failing.tick().expect("a tick");
            told
        }] {
            let told = told.borrow();
            assert_eq!(told.delivered(), ["later", "open"]);
            assert_eq!(told.exchanges[1].request_body.fragments.concat(), b"openlater");
            assert!(told.incomplete.is_empty() && told.integrity.is_empty());
        }
    }
}

#[test]
fn a_stop_before_open_exchanges_are_read_again_keeps_them_for_the_next_run() {
    let dir = TempDir::new("stopped-replay");
    let first = journal(&dir, 0);
    request(&first, "open");
    first.close().expect("closed");
    one_tick(&dir);
    let second = journal(&dir, 0);
    end(&second, "open");
    second.close().expect("closed");

    let stop = Stop::default();
    stop.stop();
    let (mut stopped, told) = tailer_with(&dir, options(), stop);
    stopped.tick().expect("a tick");
    stopped.shutdown();
    assert!(told.borrow().delivered().is_empty() && told.borrow().incomplete.is_empty());
    assert_eq!(one_tick(&dir).borrow().delivered(), ["open"]);
}

/// The Java tailer compares no sequences, so of two exchanges that began in one batch it may have
/// written down either.
#[test]
fn a_checkpoint_that_names_the_later_of_two_exchanges_in_a_batch_completes_both() {
    let dir = TempDir::new("same-batch");
    let first = journal(&dir, 1);
    whole(&first, "later");
    request(&first, "earlier");
    request(&first, "later");
    first.close().expect("closed");
    assert_eq!(one_tick(&dir).borrow().delivered(), ["later"]);
    let file = dir.join(FILE_NAME);
    let saved = std::fs::read_to_string(&file).expect("read");
    let edited = saved
        .lines()
        .map(|line| match line.strip_suffix("\\:3") {
            Some(start) if line.starts_with("open.0=") => format!("{start}\\:4\n"),
            _ => format!("{line}\n"),
        })
        .collect::<String>();
    assert_ne!(edited, saved);
    std::fs::write(&file, edited).expect("written");

    let second = journal(&dir, 1);
    end(&second, "earlier");
    end(&second, "later");
    second.close().expect("closed");
    let told = one_tick(&dir);
    assert_eq!(told.borrow().delivered(), ["earlier", "later"]);
    assert!(told.borrow().incomplete.is_empty() && told.borrow().integrity.is_empty());
}

#[test]
fn an_exchange_whose_first_segment_is_gone_is_told_as_lost() {
    let dir = TempDir::new("gone");
    let first = journal(&dir, 0);
    request(&first, "open");
    first.close().expect("closed");
    one_tick(&dir);
    for segment in segments(&dir, ".r7f") {
        std::fs::remove_file(segment).expect("removed");
    }
    let second = journal(&dir, 0);
    end(&second, "open");
    second.close().expect("closed");
    let told = one_tick(&dir);
    assert!(told.borrow().delivered().is_empty());
    assert_eq!(told.borrow().of("orphaned_end", "request_id"), [json!("open")]);
}

#[test]
fn a_journal_started_over_is_read_whatever_the_checkpoints_say() {
    let dir = TempDir::new("started-over");
    let first = journal(&dir, 0);
    whole(&first, "a");
    first.close().expect("closed");
    one_tick(&dir);
    for file in std::fs::read_dir(&*dir).expect("listed") {
        let path = file.expect("entry").path();
        if !path.ends_with(FILE_NAME) {
            std::fs::remove_file(path).expect("removed");
        }
    }
    let second = journal(&dir, 0);
    whole(&second, "b");
    second.close().expect("closed");
    assert_eq!(one_tick(&dir).borrow().delivered(), ["b"]);
}

#[test]
fn the_checkpoint_file_goes_with_the_last_segment() {
    let dir = TempDir::new("no-segments");
    let journal = journal(&dir, 0);
    whole(&journal, "a");
    journal.close().expect("closed");
    one_tick(&dir);
    let saved = std::fs::read_to_string(dir.join(FILE_NAME)).expect("kept while the segment is there");
    assert!(saved.contains("journal-0-1=-1\\:3"), "{saved}");
    for segment in segments(&dir, ".r7f") {
        std::fs::remove_file(segment).expect("removed");
    }
    one_tick(&dir);
    assert!(!dir.join(FILE_NAME).exists());
}

#[test]
fn a_checkpoint_file_that_cannot_be_read_stops_the_start() {
    let dir = TempDir::new("unreadable-checkpoints");
    std::fs::create_dir(dir.join(FILE_NAME)).expect("in its place");
    let collector = Collector::default();
    let opened = r7_tailer::tailer::Tailer::open(&dir, &dir, collector.clone(), collector, options(), Stop::default());
    assert!(opened.is_err_and(|e| e.to_string().contains(FILE_NAME)));
}
