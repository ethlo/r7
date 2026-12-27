//! The outputs together when one of them fails, and their files after a crash.

mod common;

use std::cell::RefCell;
use std::io::{self, Read};
use std::num::NonZeroUsize;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use common::*;
use r7_tailer::bodies::BodyFiles;
use r7_tailer::exchange::{End, Exchange, ExchangeListener};
use r7_tailer::frames::{Compressor, Frames, record};
use r7_tailer::json::LineOutput;
use r7_tailer::outputs::{LineBodies, Lines, Outputs};
use r7_tailer::rolling::{MIN_FILE_SIZE, Rollover, named};
use r7_tailer::warc::{WarcOptions, WarcWriter};
use serde_json::Value;

fn rollover(directory: &Path) -> Rollover {
    Rollover {
        directory: directory.to_owned(),
        prefix: "r7".to_owned(),
        max_size: MIN_FILE_SIZE,
        max_age: Duration::from_secs(3600),
    }
}

fn warc(directory: &Path, bodies: bool) -> WarcWriter {
    let options = WarcOptions {
        level: 1,
        bodies,
        index: false,
        remembered: NonZeroUsize::new(16).unwrap(),
    };
    WarcWriter::new(rollover(directory), &options).expect("opened")
}

fn body_files(directory: &Path, remembered: usize) -> LineBodies {
    let remembered = NonZeroUsize::new(remembered).unwrap();
    LineBodies::Files(Box::new(
        BodyFiles::new(rollover(directory), 1, remembered).expect("opened"),
    ))
}

fn exchange(id: &str, body: &str) -> Exchange {
    let mut exchange = Exchange::new(id.to_owned());
    exchange.client_request.start_line = Some(format!("GET /{id} HTTP/1.1").into_bytes());
    exchange.client_response.start_line = Some(b"HTTP/1.1 200 OK".to_vec());
    if !body.is_empty() {
        exchange.response_body.append(body.as_bytes());
    }
    exchange.end = Some(End {
        client_start: 1,
        client_end: 2,
        proxy_start: -1,
        proxy_first_byte_received: -1,
        proxy_end: -1,
        status: 200,
        response_body_bytes: body.len() as i64,
        ..End::default()
    });
    exchange
}

/// An output that fails as often as it is told to, before a line gets out or after.
#[derive(Clone, Default)]
struct Failing {
    lines: Rc<RefCell<Vec<Value>>>,
    failures: Rc<RefCell<usize>>,
    after_delivery: bool,
}

impl Failing {
    fn new(failures: usize, after_delivery: bool) -> Failing {
        Failing {
            failures: Rc::new(RefCell::new(failures)),
            after_delivery,
            ..Failing::default()
        }
    }
}

impl LineOutput for Failing {
    fn write_line(&mut self, line: &[u8]) -> io::Result<()> {
        let fails = *self.failures.borrow() > 0;
        if self.after_delivery || !fails {
            self.lines
                .borrow_mut()
                .push(serde_json::from_slice(line).expect("JSON"));
        }
        if fails {
            *self.failures.borrow_mut() -= 1;
            return Err(io::Error::other("this one fails"));
        }
        Ok(())
    }

    fn is_atomic(&self) -> bool {
        !self.after_delivery
    }
}

fn unpacked(bytes: &[u8]) -> String {
    let mut text = String::new();
    zstd::stream::read::Decoder::new(bytes)
        .expect("zstd")
        .read_to_string(&mut text)
        .expect("UTF-8");
    text
}

/// What the only file that ends with `suffix` holds.
fn holds(directory: &Path, suffix: &str) -> String {
    let [file] = named(directory, "r7", suffix)
        .expect("listed")
        .try_into()
        .expect("one file");
    unpacked(&std::fs::read(file).expect("read"))
}

/// The bytes a line points at.
fn at(directory: &Path, place: &Value) -> String {
    let file = std::fs::read(directory.join(place["file"].as_str().expect("a file"))).expect("sealed");
    let number = |name: &str| place[name].as_u64().expect("a number") as usize;
    unpacked(&file[number("offset")..number("offset") + number("length")])
}

fn count(text: &str, wanted: &str) -> usize {
    text.matches(wanted).count()
}

#[test]
fn a_line_that_failed_has_its_records_and_bodies_taken_back() {
    let dir = TempDir::new("taken-back");
    let out = Failing::new(1, false);
    let lines = Lines::new(Box::new(out.clone()), body_files(&dir, 16));
    let mut outputs = Outputs::new(Some(warc(&dir, false)), false, Some(lines));
    outputs.complete(&exchange("a", "the body")).expect_err("refused");
    outputs.complete(&exchange("a", "the body")).expect("written");
    outputs.complete(&exchange("b", "the body")).expect("written");
    outputs.close().expect("sealed");

    let lines = out.lines.borrow();
    assert_eq!(lines.len(), 2);
    assert_eq!(holds(&dir, ".bodies.zst"), "the body", "stored once");
    let place = |n: usize| &lines[n]["client_response"]["body_ref"];
    assert_eq!(place(0), place(1));
    assert_eq!(at(&dir, place(0)), "the body");
    let warc = holds(&dir, ".warc.zst");
    assert_eq!(count(&warc, "WARC-Type: response"), 2, "each archived once");
    for sequence in 0..5 {
        assert_eq!(count(&warc, &format!("WARC-R7-Sequence: {sequence}\r\n")), 1);
    }
    assert!(at(&dir, &lines[1]["warc"]).contains("WARC-R7-Request-Id: b\r\n"));
}

#[test]
fn records_of_a_failed_line_are_not_pointed_at_by_later_ones() {
    let dir = TempDir::new("no-revisit");
    let out = Failing::new(1, false);
    let lines = Lines::new(Box::new(out.clone()), LineBodies::Inline);
    let mut outputs = Outputs::new(Some(warc(&dir, true)), false, Some(lines));
    outputs.complete(&exchange("a", "the body")).expect_err("refused");
    outputs.complete(&exchange("a", "the body")).expect("written");
    outputs.complete(&exchange("b", "the body")).expect("written");
    outputs.close().expect("sealed");
    let warc = holds(&dir, ".warc.zst");
    assert_eq!(count(&warc, "the body"), 1);
    assert_eq!(count(&warc, "WARC-Type: revisit"), 1);
    assert_eq!(
        out.lines.borrow()[0]["client_response"].get("body"),
        None,
        "it is in the archive"
    );
}

#[test]
fn a_line_that_may_have_got_out_keeps_what_it_points_at_and_so_do_the_next_tries() {
    let dir = TempDir::new("kept");
    let out = Failing::new(4, true);
    let lines = Lines::new(Box::new(out.clone()), body_files(&dir, 16));
    let mut outputs = Outputs::new(Some(warc(&dir, false)), false, Some(lines));
    let (a, b) = (exchange("a", "body a"), exchange("b", "body b"));
    // The reader goes on with another shard after a refusal
    for _ in 0..2 {
        outputs.complete(&a).expect_err("refused");
        outputs.complete(&b).expect_err("refused");
    }
    outputs.complete(&a).expect("written");
    outputs.complete(&b).expect("written");
    outputs.complete(&exchange("c", "body c")).expect("written");
    outputs.close().expect("sealed");

    let lines = out.lines.borrow();
    assert_eq!(lines.len(), 7);
    for n in 0..4 {
        assert_eq!(lines[n]["warc"], lines[n + 2]["warc"]);
        assert_eq!(
            lines[n]["client_response"]["body_ref"],
            lines[n + 2]["client_response"]["body_ref"]
        );
    }
    let named = |n: usize, id: &str| at(&dir, &lines[n]["warc"]).contains(&format!("Request-Id: {id}\r\n"));
    assert!(named(0, "a") && named(1, "b") && named(6, "c"));
    assert_eq!(count(&holds(&dir, ".warc.zst"), "WARC-Type: response"), 3);
    assert_eq!(holds(&dir, ".bodies.zst"), "body abody bbody c");
}

#[test]
fn bodies_are_where_the_settings_say_and_nowhere_else() {
    let dir = TempDir::new("where");
    let out = Failing::default();
    let lines = Lines::new(Box::new(out.clone()), LineBodies::Inline);
    let mut outputs = Outputs::new(Some(warc(&dir, false)), true, Some(lines));
    outputs.complete(&exchange("empty", "")).expect("written");
    outputs.complete(&exchange("a", "same body")).expect("written");
    outputs.complete(&exchange("b", "same body")).expect("written");
    outputs.close().expect("sealed");
    let lines = out.lines.borrow();
    assert!(lines[0].get("warc").is_none() && lines[1].get("warc").is_some());
    assert!(lines[2]["client_response"].get("body").is_some());
    let archive = holds(&dir, ".warc.zst");
    assert!(!archive.contains("same body") && !archive.contains("revisit") && !archive.contains("empty"));
    assert_eq!(count(&archive, "WARC-Truncated: unspecified"), 2);
    assert_eq!(count(&archive, "WARC-Payload-Digest:"), 2);

    let dir = TempDir::new("nowhere");
    let out = Failing::default();
    let lines = Lines::new(Box::new(out.clone()), LineBodies::None);
    let mut outputs = Outputs::new(Some(warc(&dir, false)), false, Some(lines));
    outputs.complete(&exchange("a", "a body")).expect("written");
    outputs.close().expect("sealed");
    assert_eq!(out.lines.borrow()[0]["client_response"].get("body"), None);
    assert_eq!(out.lines.borrow()[0]["client_response"]["body_bytes"], 6);

    let dir = TempDir::new("archive-alone");
    let mut outputs = Outputs::new(Some(warc(&dir, true)), false, None);
    outputs.complete(&exchange("a", "a body")).expect("written");
    outputs.close().expect("sealed");
    assert!(holds(&dir, ".warc.zst").contains("a body"));
}

#[test]
fn a_body_is_pointed_at_in_its_own_file_only() {
    let dir = TempDir::new("per-file");
    let out = Failing::default();
    let lines = Lines::new(Box::new(out.clone()), body_files(&dir, 2));
    let mut outputs = Outputs::new(None, false, Some(lines));
    // xorshift: a file is full after compression
    let mut state = 1u64;
    let noise: String = std::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        char::from(b' ' + (state % 95) as u8)
    })
    .take(100_000)
    .collect();
    for (id, body) in [
        ("a", "small"),
        ("b", &noise),
        ("c", "small"),
        ("d", "2"),
        ("e", "3"),
        ("f", "small"),
    ] {
        outputs.complete(&exchange(id, body)).expect("written");
    }
    outputs.close().expect("sealed");
    let lines = out.lines.borrow();
    let place = |n: usize| &lines[n]["client_response"]["body_ref"];
    assert_eq!(place(0)["file"], place(1)["file"]);
    assert_ne!(place(0)["file"], place(2)["file"]);
    assert_ne!(place(2), place(5), "only two are remembered");
    for (n, body) in [(0, "small"), (1, noise.as_str()), (2, "small"), (5, "small")] {
        assert_eq!(at(&dir, place(n)), body);
    }
    assert_eq!(named(&dir, "r7", ".bodies.zst").expect("listed").len(), 2);
}

/// The offsets of the frames in `file`.
fn frames(file: &Path) -> Vec<usize> {
    let file = std::fs::File::open(file).expect("opened");
    let mut frames = Frames::of(&file).expect("opened");
    let mut starts = Vec::new();
    while let Some((start, _)) = frames.next_frame().expect("read") {
        starts.push(start as usize);
    }
    starts
}

/// A WARC file with exchanges `a` and `b`, of two records each, left open as by a crash.
fn left_open(directory: &Path) -> (std::path::PathBuf, Vec<u8>, Vec<usize>) {
    let mut writer = warc(directory, true);
    for id in ["a", "b"] {
        let written = writer.write(&exchange(id, id)).expect("written").expect("records");
        writer.commit(written);
    }
    drop(writer);
    let [open] = named(directory, "r7", ".warc.zst.open")
        .expect("listed")
        .try_into()
        .expect("one file");
    let bytes = std::fs::read(&open).expect("read");
    let starts = frames(&open);
    assert_eq!(starts.len(), 5);
    (open, bytes, starts)
}

#[test]
fn an_archive_left_open_keeps_its_whole_exchanges() {
    let whole =
        |bytes: &[u8], starts: &[usize], n: usize| bytes[..starts.get(n).copied().unwrap_or(bytes.len())].to_vec();
    type Damage = fn(&mut Vec<u8>, &[usize]);
    let cases: [(&str, Damage, usize); 6] = [
        ("whole", |_, _| {}, 5),
        ("torn record", |bytes, _| bytes.truncate(bytes.len() - 3), 3),
        ("half an exchange", |bytes, starts| bytes.truncate(starts[4]), 3),
        ("damaged record", |bytes, starts| bytes[starts[3] + 60] ^= 0x55, 3),
        ("only the first record", |bytes, starts| bytes.truncate(starts[1]), 0),
        ("not even that", |bytes, _| bytes.truncate(20), 0),
    ];
    for (name, damage, kept) in cases {
        let dir = TempDir::new("left-open");
        let (open, bytes, starts) = left_open(&dir);
        let mut damaged = bytes.clone();
        damage(&mut damaged, &starts);
        std::fs::write(&open, damaged).expect("written");
        drop(warc(&dir, true));
        assert!(!open.exists(), "{name}");
        let sealed = named(&dir, "r7", ".warc.zst").expect("listed");
        match kept {
            0 => assert!(sealed.is_empty(), "{name}"),
            kept => assert!(
                std::fs::read(&sealed[0]).expect("read") == whole(&bytes, &starts, kept),
                "{name}"
            ),
        }
    }
}

#[test]
fn archives_of_older_tailers_left_open_are_kept_by_their_own_rules() {
    for (marker, kept) in [("WARC-X-R7-Group-End: true\r\n", 3), ("", 4)] {
        let dir = TempDir::new("older");
        let (open, _, _) = left_open(&dir);
        // The same records marked in the older way, without the last one
        let file = std::fs::File::open(&open).expect("opened");
        let mut records = Vec::new();
        let mut read = Frames::of(&file).expect("opened");
        let mut compressor = Compressor::new(1).expect("a level");
        while let Some((_, frame)) = read.next_frame().expect("read") {
            let mut text = String::new();
            record(frame)
                .expect("a frame")
                .read_to_string(&mut text)
                .expect("UTF-8");
            let text = text.replace("WARC-R7-Group-End: true\r\n", marker);
            records.push(compressor.frame(text.as_bytes()).expect("compressed"));
        }
        std::fs::write(&open, records[..4].concat()).expect("written");
        drop(warc(&dir, true));
        let [sealed] = named(&dir, "r7", ".warc.zst").expect("listed").try_into().expect("one");
        assert!(
            std::fs::read(sealed).expect("read") == records[..kept].concat(),
            "{marker}"
        );
    }
}

#[test]
fn body_files_left_open_keep_the_bodies_before_the_damage() {
    for (name, kept) in [("torn", 2), ("damaged", 1)] {
        let dir = TempDir::new("bodies-open");
        let lines = Lines::new(Box::new(Failing::default()), body_files(&dir, 4));
        let mut outputs = Outputs::new(None, false, Some(lines));
        for body in ["the first", "the second", "the third"] {
            outputs.complete(&exchange(body, body)).expect("written");
        }
        drop(outputs);
        let [open] = named(&dir, "r7", ".bodies.zst.open")
            .expect("listed")
            .try_into()
            .expect("one");
        let mut bytes = std::fs::read(&open).expect("read");
        let starts = frames(&open);
        match name {
            "torn" => bytes.truncate(bytes.len() - 1),
            _ => bytes[starts[1] + 10] ^= 1,
        }
        std::fs::write(&open, bytes).expect("written");
        drop(body_files(&dir, 4));
        assert_eq!(
            holds(&dir, ".bodies.zst"),
            ["the first", "the second"][..kept].concat(),
            "{name}"
        );
    }
}

#[test]
fn an_index_is_made_for_a_file_sealed_after_a_crash_and_a_torn_one_is_made_again() {
    let dir = TempDir::new("index");
    let (open, _, _) = left_open(&dir);
    let base = open.to_string_lossy().replace(".warc.zst.open", "");
    std::fs::write(format!("{base}.cdxj.open"), "torn").expect("written");
    let options = WarcOptions {
        level: 1,
        bodies: true,
        index: true,
        remembered: NonZeroUsize::MIN,
    };
    drop(WarcWriter::new(rollover(&dir), &options).expect("opened"));
    let index = std::fs::read_to_string(format!("{base}.cdxj")).expect("there");
    let lines: Vec<&str> = index.lines().collect();
    assert_eq!(lines.len(), 2);
    for (line, id) in lines.iter().zip(["a", "b"]) {
        let entry: Value = serde_json::from_str(&line[line.find('{').expect("JSON")..]).expect("JSON");
        let number = |name: &str| {
            entry[name]
                .as_str()
                .and_then(|n| n.parse::<usize>().ok())
                .expect("a number")
        };
        let place = serde_json::json!({
            "file": entry["filename"], "offset": number("offset"), "length": number("length"),
        });
        let record = at(&dir, &place);
        assert!(record.starts_with("WARC/1.1\r\nWARC-Type: response\r\n"));
        assert!(record.contains(&format!("Request-Id: {id}\r\n")));
        assert_eq!(count(&record, "WARC/1.1"), 1);
    }
    assert!(!Path::new(&format!("{base}.cdxj.open")).exists());
}

#[test]
fn a_response_without_a_status_line_is_archived_and_not_indexed() {
    let dir = TempDir::new("no-status-line");
    let options = WarcOptions {
        level: 1,
        bodies: true,
        index: true,
        remembered: NonZeroUsize::MIN,
    };
    let mut warc = WarcWriter::new(rollover(&dir), &options).expect("opened");
    for (id, start_line) in [
        ("a", "HTTP/1.1 200 OK"),
        ("b", "not a status line"),
        ("c", "HTTP/1.1 404 Not Found"),
    ] {
        let mut exchange = exchange(id, "");
        exchange.client_response.start_line = Some(start_line.into());
        let written = warc.write(&exchange).expect("written").expect("records");
        warc.commit(written);
    }
    warc.close().expect("sealed");
    assert!(holds(&dir, ".warc.zst").contains("not a status line"));
    let index = std::fs::read_to_string(&common::segments(&dir, ".cdxj")[0]).expect("an index");
    let status = |line: &str| {
        let entry: Value = serde_json::from_str(&line[line.find('{').expect("JSON")..]).expect("JSON");
        entry["status"].as_str().expect("a status").to_owned()
    };
    assert_eq!(index.lines().map(status).collect::<Vec<_>>(), ["200", "404"]);
}
