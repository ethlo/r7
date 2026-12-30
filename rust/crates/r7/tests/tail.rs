//! `r7 tail`: its configuration, and stops, kills and restarts while the journal is
//! written.

#[path = "../../r7-tailer/tests/common/mod.rs"]
mod common;

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::*;
use r7_journal::Journal;
use r7_tailer::frames::{Frames, record};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::Value;

const PATIENCE: Duration = Duration::from_secs(60);

struct Program {
    dir: TempDir,
    journal: Journal,
}

impl Program {
    /// Every directory of the settings is in the test's own.
    fn new(name: &str, settings: &str) -> Program {
        let dir = TempDir::new(name);
        std::fs::create_dir(dir.join("journals")).expect("a directory");
        let settings = format!("journal_dir: journals\ncheckpoint_dir: checkpoints\npoll_interval: 50ms\n{settings}");
        std::fs::write(dir.join("tailer.yaml"), settings).expect("written");
        let journal = journal(&dir.join("journals"), 1);
        Program { dir, journal }
    }

    fn start(&self) -> Running {
        Running(command(&self.dir).spawn().expect("started"))
    }

    fn write(&self, ids: std::ops::Range<usize>) {
        for id in ids {
            let id = format!("req-{id}");
            request(&self.journal, &id);
            body(&self.journal, &id, &format!("body of {id}"));
            end(&self.journal, &id);
        }
    }

    /// The ids of the lines in files, sealed or not, a line being written left out.
    fn lines_in_files(&self) -> Vec<String> {
        let mut ids = Vec::new();
        for file in files(&self.dir.join("json")) {
            let text = std::fs::read_to_string(file).unwrap_or_default();
            ids.extend(text.split_inclusive('\n').filter(|l| l.ends_with('\n')).map(id_of));
        }
        ids
    }
}

/// Does not outlive a test that fails.
struct Running(Child);

impl std::ops::Deref for Running {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for Running {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn command(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_r7"));
    command.arg("tail").current_dir(dir).env_clear();
    command.stdout(Stdio::piped()).stderr(Stdio::null());
    command
}

fn files(directory: &Path) -> Vec<PathBuf> {
    let listed = std::fs::read_dir(directory).into_iter().flatten();
    let mut files: Vec<PathBuf> = listed.map(|entry| entry.expect("listed").path()).collect();
    files.sort();
    files
}

fn id_of(line: &str) -> String {
    let line: Value = serde_json::from_str(line).expect("a line of JSON");
    line["request_id"].as_str().expect("an id").to_owned()
}

fn ids(ids: std::ops::Range<usize>) -> Vec<String> {
    ids.map(|id| format!("req-{id}")).collect()
}

fn send(program: &Child, signal: Signal) {
    let pid = Pid::from_raw(i32::try_from(program.id()).expect("a pid")).expect("a pid");
    kill_process(pid, signal).expect("sent");
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let begun = Instant::now();
    while !done() {
        assert!(begun.elapsed() < PATIENCE, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn every_exchange_has_one_line_across_a_stop() {
    let program = Program::new(
        "program-stop",
        "warc:\n  output_dir: warc\n  cdxj_index: true\njson:\n  output: stdout\n",
    );
    let mut open: Option<String> = None;
    for (signal, status, written) in [(Signal::TERM, 143, 0..500), (Signal::INT, 130, 500..700)] {
        let mut running = program.start();
        let mut lines = BufReader::new(running.stdout.take().expect("piped")).lines();
        program.write(written.clone());
        for expected in open.into_iter().chain(ids(written)) {
            assert_eq!(id_of(&lines.next().expect("a line").expect("read")), expected);
        }
        let begun = format!("open-{status}");
        request(&program.journal, &begun);
        program.journal.flush().expect("flushed");
        send(&running, signal);
        assert_eq!(running.wait().expect("waited").code(), Some(status));
        assert!(lines.next().is_none(), "nothing more");
        end(&program.journal, &begun);
        open = Some(begun);

        let archive = files(&program.dir.join("warc"));
        let ends = |extension: &str| {
            archive
                .iter()
                .filter(|f| f.to_string_lossy().ends_with(extension))
                .count()
        };
        assert_eq!(ends(".open"), 0, "every file is finished: {archive:?}");
        assert_eq!(ends(".warc.zst"), ends(".cdxj"), "{archive:?}");
    }
    let mut archived = 0;
    for file in files(&program.dir.join("warc")) {
        if file.to_string_lossy().ends_with(".zst") {
            let file = std::fs::File::open(file).expect("opened");
            let mut frames = Frames::of(&file).expect("read");
            while let Some((_, frame)) = frames.next_frame().expect("read") {
                let mut text = Vec::new();
                record(frame).expect("a frame").read_to_end(&mut text).expect("whole");
                let head = String::from_utf8_lossy(&text);
                archived += usize::from(head.contains("WARC-Type: request") && head.contains("body of req-"));
            }
        }
    }
    assert_eq!(archived, 700, "each request once");
}

#[test]
fn no_exchange_is_lost_to_a_kill() {
    let program = Program::new(
        "program-kill",
        "warc:\n  enabled: false\njson:\n  output: file\n  output_dir: json\n",
    );
    const EACH: usize = 400;
    for round in 0..4 {
        let written = round * EACH..(round + 1) * EACH;
        let mut running = program.start();
        std::thread::scope(|scope| {
            scope.spawn(|| program.write(written.clone()));
            // In the middle of the work, not after it
            wait_until("lines are written", || {
                program.lines_in_files().len() > written.start + 20
            });
            running.kill().expect("killed");
            running.wait().expect("waited");
        });
    }
    let mut running = program.start();
    let all = ids(0..4 * EACH);
    let last = all.last().expect("some");
    wait_until("the last line is written", || program.lines_in_files().contains(last));
    send(&running, Signal::TERM);
    assert_eq!(running.wait().expect("waited").code(), Some(143));

    let lines = program.lines_in_files();
    let missing: Vec<&String> = all.iter().filter(|id| !lines.contains(id)).collect();
    assert!(missing.is_empty(), "{} lines, and none for {missing:?}", lines.len());
    assert!(
        files(&program.dir.join("json"))
            .iter()
            .all(|f| f.extension().is_some_and(|e| e == "jsonl"))
    );
}

#[test]
fn settings_that_are_wrong_end_the_program_with_what_is_wrong() {
    let dir = TempDir::new("program-settings");
    std::fs::write(dir.join("mine.yaml"), "json:\n  output: kafka\n").expect("written");
    let mut command = command(&dir);
    command.env("R7_TAILER_CONFIG", "mine.yaml").stderr(Stdio::piped());
    let out = command.output().expect("ended");
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "mine.yaml:2:3: json.output: expected one of stdout, file, got 'kafka'\nmine.yaml: 1 error\n"
    );
    let checked = command.arg("--validate-only").output().expect("ended");
    assert_eq!((checked.status.code(), checked.stderr), (Some(1), out.stderr));
}

/// Left unseen, the tailer would run on the defaults.
#[test]
fn the_variable_by_its_old_name_is_refused() {
    let dir = TempDir::new("program-old-name");
    let mut command = command(&dir);
    command.arg("--validate-only").stderr(Stdio::piped());
    command.env("TAILER_CONFIG", "mine.yaml");
    for new_name in [None, Some(" ")] {
        if let Some(blank) = new_name {
            command.env("R7_TAILER_CONFIG", blank);
        }
        let out = command.output().expect("ended");
        assert_eq!(out.status.code(), Some(1));
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains("Rename the variable."), "{said}");
    }
}

#[test]
fn settings_are_checked_without_reading_a_journal() {
    let dir = TempDir::new("program-check");
    let mut check = command(&dir);
    check.arg("--validate-only").stderr(Stdio::piped());
    let mut says = |expected: &str| {
        let out = check.output().expect("ended");
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    };
    says("The built-in defaults OK (no tailer.yaml)\n");
    std::fs::write(dir.join("tailer.yaml"), "json:\n  output: stdout\n").expect("written");
    says("tailer.yaml OK\n");
    assert_eq!(files(&dir).len(), 1, "nothing is opened");
}

/// Not at the pace the gateway writes, which wakes a tailer that has nothing else to wait for.
#[test]
fn what_fails_is_tried_again_each_interval() {
    for (name, told) in [
        ("warc", "Could not finish an output file"),
        ("checkpoints", "Could not save"),
    ] {
        let program = Program::new(
            &format!("program-retried-{name}"),
            "warc:\n  output_dir: warc\n  max_file_size: 64KB\njson:\n  enabled: false\n",
        );
        let mut running = Running(command(&program.dir).stderr(Stdio::piped()).spawn().expect("started"));
        let stderr = BufReader::new(running.stderr.take().expect("piped"));
        let failed = Arc::new(AtomicUsize::new(0));
        let counted = failed.clone();
        let reader = std::thread::spawn(move || {
            for line in stderr.lines() {
                if line.expect("read").contains(told) {
                    counted.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        program.write(0..1);
        for directory in ["warc", "checkpoints"] {
            let directory = program.dir.join(directory);
            wait_until("both directories are in use", || !files(&directory).is_empty());
        }
        // The file is still open, and will be full. The checkpoints are written as a segment is
        // finished. No name can be given to one without its directory
        let moved = Instant::now();
        std::fs::rename(program.dir.join(name), program.dir.join("away")).expect("moved");
        let mut state = 1_u64;
        for id in 0..40 {
            let mut digits = String::new();
            while digits.len() < 20_000 {
                state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                digits += &format!("{state:016x}");
            }
            let id = format!("large-{id}");
            request(&program.journal, &id);
            body(&program.journal, &id, &digits);
            end(&program.journal, &id);
        }

        // Not at once on a disk that takes its time to sync
        wait_until("it is tried again", || failed.load(Ordering::SeqCst) > 1);
        let begun = Instant::now();
        let mut id = 0;
        while begun.elapsed() < Duration::from_millis(600) {
            id += 1;
            let id = format!("no-body-{id}");
            request(&program.journal, &id);
            end(&program.journal, &id);
            program.journal.flush().expect("flushed");
            std::thread::sleep(Duration::from_millis(1));
        }
        running.kill().expect("killed");
        let intervals = usize::try_from(moved.elapsed().as_millis() / 50).expect("few") + 2;
        running.wait().expect("waited");
        reader.join().expect("read to the end");
        let failed = failed.load(Ordering::SeqCst);
        assert!(failed <= intervals, "{name}: {failed} times in {intervals} intervals");
    }
}

/// A log collector that hangs: the pipe is full, and stays so.
#[test]
fn a_reader_that_stopped_reading_does_not_keep_it_from_stopping() {
    let program = Program::new("program-blocked", "warc:\n  output_dir: warc\njson:\n  bodies: none\n");
    let mut running = program.start();
    let mut out = running.stdout.take().expect("piped");
    program.write(0..1000);
    // Until no more goes in. Half of what it holds, as a line does not always fit in what is left of a page
    let holds = rustix::pipe::fcntl_getpipe_size(&out).expect("a pipe") as u64;
    let mut before = 0;
    wait_until("the pipe is full", || {
        std::thread::sleep(Duration::from_millis(50));
        let waiting = rustix::io::ioctl_fionread(&out).expect("a pipe");
        waiting > holds / 2 && std::mem::replace(&mut before, waiting) == waiting
    });
    send(&running, Signal::TERM);
    assert_eq!(running.wait().expect("waited").code(), Some(143));
    let archive = files(&program.dir.join("warc"));
    assert!(
        archive.iter().all(|f| !f.to_string_lossy().ends_with(".open")),
        "{archive:?}"
    );

    let mut text = String::new();
    out.read_to_string(&mut text).expect("read");
    // Perhaps cut off in a line, which is then written again
    let whole = text.split_inclusive('\n').filter(|l| l.ends_with('\n'));
    let mut written: Vec<String> = whole.map(id_of).collect();
    assert!((1..1000).contains(&written.len()));

    let mut running = program.start();
    let lines = BufReader::new(running.stdout.take().expect("piped")).lines();
    written.extend(lines.take(1000 - written.len()).map(|l| id_of(&l.expect("a line"))));
    assert_eq!(written, ids(0..1000), "from where it stopped, with nothing twice");
    send(&running, Signal::TERM);
    assert_eq!(running.wait().expect("waited").code(), Some(143));
}
