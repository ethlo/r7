//! The `r7-tailer` program: its configuration, and stops, kills and restarts while the journal is
//! written.

mod common;

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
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

    fn start(&self) -> Child {
        command(&self.dir).spawn().expect("started")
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

fn command(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_r7-tailer"));
    command.current_dir(dir).env_clear();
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
    let running = program.start();
    let all = ids(0..4 * EACH);
    let last = all.last().expect("some");
    wait_until("the last line is written", || program.lines_in_files().contains(last));
    send(&running, Signal::TERM);
    assert_eq!(running.wait_with_output().expect("waited").status.code(), Some(143));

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
    command.env("TAILER_CONFIG", "mine.yaml").stderr(Stdio::piped());
    let out = command.output().expect("ended");
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "mine.yaml:2:3: json.output: expected one of stdout, file, got 'kafka'\nmine.yaml: 1 error\n"
    );
}

/// Not at the pace the gateway writes, which wakes a tailer that has nothing else to wait for.
#[test]
fn a_file_that_cannot_be_finished_is_tried_again_each_interval() {
    let program = Program::new(
        "program-finish",
        "warc:\n  output_dir: warc\n  max_file_age: 20ms\njson:\n  enabled: false\n",
    );
    let mut running = command(&program.dir).stderr(Stdio::piped()).spawn().expect("started");
    let mut told = BufReader::new(running.stderr.take().expect("piped")).lines();
    program.write(0..1);
    let warc = program.dir.join("warc");
    wait_until("a file is begun", || !files(&warc).is_empty());
    // To be moved, a file needs its directory
    std::fs::rename(&warc, program.dir.join("away")).expect("moved");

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
    let intervals = usize::try_from(begun.elapsed().as_millis() / 50).expect("few") + 1;
    running.wait().expect("waited");
    let failed = told
        .by_ref()
        .map(|l| l.expect("read"))
        .filter(|l| l.starts_with("Could not finish an output file"))
        .count();
    assert!(
        (1..=intervals).contains(&failed),
        "{failed} times in {intervals} intervals"
    );
}
