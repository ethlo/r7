//! The files written of the journal in compat/outputs, against those the Java tailer wrote.
//! and the marks of what is missing, which it did not have.

mod common;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Read;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use common::*;
use r7_journal::events::{Checksum, Level};
use r7_tailer::bodies::BodyFiles;
use r7_tailer::exchange::{Body, End, Exchange, ExchangeListener, Head};
use r7_tailer::frames::{Frames, record};
use r7_tailer::integrity::Silent;
use r7_tailer::outputs::{LineBodies, LineFiles, Lines, Outputs};
use r7_tailer::rolling::Rollover;
use r7_tailer::tailer::{Stop, Tailer};
use r7_tailer::warc::{WarcOptions, WarcWriter};
use regex::{Captures, Regex};

fn compat() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../compat")
}

fn rollover(directory: &Path) -> Rollover {
    Rollover {
        directory: directory.to_owned(),
        prefix: "r7".to_owned(),
        max_size: 1 << 30,
        max_age: Duration::from_secs(3600),
    }
}

const REMEMBERED: NonZeroUsize = NonZeroUsize::new(100).unwrap();

fn warc(directory: &Path, bodies: bool) -> WarcWriter {
    let options = WarcOptions {
        level: 9,
        bodies,
        index: true,
        remembered: REMEMBERED,
    };
    WarcWriter::new(rollover(directory), &options).expect("opened")
}

fn files(directory: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(directory)
        .expect("listed")
        .map(|entry| entry.expect("an entry").path())
        .collect();
    files.sort();
    files
}

fn read(outputs: Outputs) {
    let dir = TempDir::new(&format!("journals-{:?}", std::thread::current().id()));
    for segment in files(&compat().join("outputs/segments")) {
        std::fs::copy(&segment, dir.join(segment.file_name().unwrap())).expect("copied");
    }
    let mut tailer = Tailer::open(&dir, &dir, outputs, Silent, options(), Stop::default()).expect("opened");
    assert!(!tailer.tick().expect("a tick").stalled);
    tailer.listener_mut().close().expect("sealed");
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

/// `OutputsCompatTest.check`: what differs between runs is replaced the same way.
fn check(directory: &Path, name: &str) {
    let called = |file: &Path| file.file_name().unwrap().to_string_lossy().into_owned();
    let extension = |file: &str| file[file.find('.').expect("an extension")..].to_owned();
    let written = files(directory);
    let mut texts: BTreeMap<String, String> = BTreeMap::new();
    let mut starts: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for path in &written {
        let extension = extension(&called(path));
        let text = if extension.ends_with(".zst") {
            let file = std::fs::File::open(path).expect("opened");
            let mut frames = Frames::of(&file).expect("opened");
            let mut text = String::new();
            let mut at = Vec::new();
            while let Some((offset, frame)) = frames.next_frame().expect("read") {
                let mut bytes = Vec::new();
                record(frame).expect("a frame").read_to_end(&mut bytes).expect("whole");
                text.push_str(&latin1(&bytes));
                if extension != ".warc.zst" {
                    text.push_str("\n--- end of frame\n");
                }
                at.push(offset);
            }
            assert_eq!(frames.end(), frames.size());
            at.push(frames.end());
            starts.insert(called(path), at);
            text
        } else {
            std::fs::read_to_string(path).expect("UTF-8")
        };
        assert!(texts.insert(extension, text).is_none(), "one file of each kind");
    }

    let frames = |file: &str, offset: &str, length: &str| {
        let at = |wanted: u64| {
            starts[file]
                .binary_search(&wanted)
                .expect("a frame starts or ends there")
        };
        let offset: u64 = offset.parse().expect("a number");
        let first = at(offset);
        format!(
            "[{first},{}]",
            at(offset + length.parse::<u64>().expect("a number")) - first
        )
    };
    let in_line = Regex::new(r#"("file":"([^"]+)",)"offset":(\d+),"length":(\d+)"#).unwrap();
    let in_index = Regex::new(r#""length": "(\d+)", "offset": "(\d+)"(, "filename": "([^"]+)")"#).unwrap();
    let id = Regex::new("urn:uuid:[0-9a-f-]{36}").unwrap();
    let opened = Regex::new("(WARC-Type: warcinfo\r\nWARC-Record-ID: <[^>]+>\r\nWARC-Date: )[0-9TZ:.-]+").unwrap();
    for (extension_of, text) in texts {
        let text = in_line.replace_all(&text, |m: &Captures<'_>| {
            format!("{}\"frame\":{}", &m[1], frames(&m[2], &m[3], &m[4]))
        });
        let mut text = in_index
            .replace_all(&text, |m: &Captures<'_>| {
                format!("\"frame\": {}{}", frames(&m[4], &m[2], &m[1]), &m[3])
            })
            .into_owned();
        for path in &written {
            let file = called(path);
            text = text.replace(&file, &format!("{{{}}}", &extension(&file)[1..]));
        }
        let mut ids: Vec<String> = Vec::new();
        let text = id.replace_all(&text, |m: &Captures<'_>| {
            let known = ids.iter().position(|id| *id == m[0]).unwrap_or_else(|| {
                ids.push(m[0].to_owned());
                ids.len() - 1
            });
            format!("urn:uuid:{known}")
        });
        let text = opened.replace(&text, "${1}{now}").replace("\r\n", "{cr}\n");
        let golden = format!("outputs/{name}{}", extension_of.trim_end_matches(".zst"));
        let expected = std::fs::read_to_string(compat().join(&golden)).expect("read");
        for (n, (expected, actual)) in expected.lines().zip(text.lines()).enumerate() {
            assert_eq!(actual, expected, "{golden}:{}", n + 1);
        }
        assert_eq!(text, expected, "{golden}");
    }
}

#[test]
fn an_archive_of_every_exchange_and_lines_that_point_into_it() {
    let out = TempDir::new("archive");
    let lines = Lines::new(
        Box::new(LineFiles::new(rollover(&out)).expect("opened")),
        LineBodies::Inline,
    );
    read(Outputs::new(Some(warc(&out, true)), false, Some(lines)));
    check(&out, "archive");
}

#[test]
fn an_archive_without_the_bodies_which_have_files_of_their_own() {
    let out = TempDir::new("bodies-apart");
    let bodies = BodyFiles::new(rollover(&out), 3, REMEMBERED).expect("opened");
    let lines = Lines::new(
        Box::new(LineFiles::new(rollover(&out)).expect("opened")),
        LineBodies::Files(Box::new(bodies)),
    );
    read(Outputs::new(Some(warc(&out, false)), true, Some(lines)));
    check(&out, "bodies-apart");
}

#[test]
fn addresses_have_the_keys_java_gives_them() {
    let text = std::fs::read_to_string(compat().join("vectors/url-keys.json")).expect("read");
    let keys: BTreeMap<String, String> = serde_json::from_str(&text).expect("JSON");
    assert!(keys.len() > 30);
    for (url, key) in keys {
        assert_eq!(r7_tailer::cdxj::url_key(&url), key, "{url}");
    }
}

#[derive(Clone, Default)]
struct Line(Rc<RefCell<Vec<u8>>>);
impl std::io::Write for Line {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().write(bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Its records are of the heads that were journaled, so a body whose head was lost is in none; and
/// damaged bytes are never archived.
#[test]
fn a_body_that_is_not_archived_is_in_the_line() {
    let dir = TempDir::new("lost-head");
    let mut exchange = Exchange::new("req-1".to_owned());
    exchange.client_request.start_line = Some(b"GET / HTTP/1.1".to_vec());
    exchange.request_body.append(b"the question");
    exchange.client_response.start_line = Some(b"HTTP/1.1 200 OK".to_vec());
    exchange.response_body.append(b"the answer");
    exchange.end = Some(End::default());
    let encoded = "dGhlIGFuc3dlcg==";
    for (case, in_line) in [("whole", false), ("damaged", true), ("without its head", true)] {
        match case {
            "damaged" => exchange.end.as_mut().expect("ended").response_checksum = Checksum::Recorded(1),
            "without its head" => {
                exchange.end = Some(End::default());
                exchange.client_response.start_line = None;
            }
            _ => {}
        }
        let line = Line::default();
        let lines = Lines::new(Box::new(line.clone()), LineBodies::Inline);
        let mut outputs = Outputs::new(Some(warc(&dir, true)), false, Some(lines));
        outputs.complete(&exchange).expect("written");
        let line = String::from_utf8(line.0.take()).expect("UTF-8");
        assert!(line.contains("\"warc\""), "{line}");
        assert!(
            !line.contains("dGhlIHF1ZXN0aW9u") && !line.contains("the question"),
            "{line}"
        );
        assert_eq!(line.contains(encoded) || line.contains("the answer"), in_line, "{line}");
    }
}

/// Levels and checksums say what was journaled, so what is not here was lost.
#[test]
fn what_was_journaled_and_is_lost_is_marked_in_the_line() {
    type Change = fn(&mut Exchange);
    let whole = || {
        let mut exchange = Exchange::new("req-1".to_owned());
        for head in [
            &mut exchange.client_request,
            &mut exchange.upstream_request,
            &mut exchange.upstream_response,
            &mut exchange.client_response,
        ] {
            head.level = Some(Level::Full);
        }
        exchange.request_body.append(b"the question");
        exchange.response_body.append(b"the answer");
        exchange.end = Some(End {
            proxy_start: 1,
            proxy_first_byte_received: 2,
            request_checksum: exchange.request_body.observed,
            response_checksum: exchange.response_body.observed,
            ..End::default()
        });
        exchange
    };
    let no_responses: Change = |e| {
        e.upstream_response = Head::default();
        e.client_response = Head::default();
    };
    let not_journaled: Change = |e| {
        e.upstream_response = Head::default();
        e.client_response = Head::default();
        e.response_body = Body::default();
        e.end.as_mut().expect("ended").response_checksum = Checksum::NotRecorded;
    };
    let answered_by_r7: Change = |e| {
        e.upstream_request = Head::default();
        e.upstream_response = Head::default();
        let end = e.end.as_mut().expect("ended");
        end.proxy_start = -1;
        end.proxy_first_byte_received = -1;
    };
    let cases: [(&str, Change, &[&str]); 9] = [
        ("whole", |_| {}, &[]),
        (
            "request body",
            |e| e.request_body = Body::default(),
            &["client_request.body_missing"],
        ),
        (
            "response body",
            |e| e.response_body = Body::default(),
            &["client_response.body_missing"],
        ),
        (
            "upstream request",
            |e| e.upstream_request = Head::default(),
            &["upstream_request.head_missing"],
        ),
        (
            "upstream response",
            |e| e.upstream_response = Head::default(),
            &["upstream_response.head_missing"],
        ),
        (
            "client response",
            |e| e.client_response = Head::default(),
            &["client_response.head_missing"],
        ),
        (
            "both responses",
            no_responses,
            &["upstream_response.head_missing", "client_response.head_missing"],
        ),
        ("responses not journaled", not_journaled, &[]),
        ("answered by r7", answered_by_r7, &[]),
    ];
    for (case, change, expected) in cases {
        let mut exchange = whole();
        change(&mut exchange);
        for bodies in [LineBodies::Inline, LineBodies::None] {
            let line = Line::default();
            let mut outputs = Outputs::new(None, false, Some(Lines::new(Box::new(line.clone()), bodies)));
            outputs.complete(&exchange).expect("written");
            let line: serde_json::Value = serde_json::from_slice(&line.0.take()).expect("JSON");
            let mut marked = Vec::new();
            for leg in [
                "client_request",
                "upstream_request",
                "upstream_response",
                "client_response",
            ] {
                for mark in ["body_missing", "head_missing"] {
                    if line[leg][mark] == true {
                        marked.push(format!("{leg}.{mark}"));
                    }
                }
            }
            assert_eq!(marked, expected, "{case}: {line}");
        }
    }
}
