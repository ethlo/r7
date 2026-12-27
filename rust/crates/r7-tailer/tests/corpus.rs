//! `compat/journal`: what the Java tailer made of the golden journals, byte for byte.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{Collector, TempDir};
use r7_tailer::exchange::Exchange;
use r7_tailer::json::{Bodies, write_line};
use r7_tailer::reassembly::ReassemblyOptions;
use r7_tailer::tailer::{Stop, Tailer};
use serde_json::json;

fn cases() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../compat/journal");
    let mut cases: Vec<PathBuf> = std::fs::read_dir(root)
        .expect("the corpus")
        .map(|entry| entry.expect("an entry").path())
        .filter(|path| path.is_dir())
        .collect();
    cases.sort();
    assert!(cases.len() >= 6, "{cases:?}");
    cases
}

fn lines(exchanges: &[Exchange], bodies: Bodies<'_>) -> String {
    let mut out = Vec::new();
    for exchange in exchanges {
        write_line(&mut out, exchange, None, bodies, None);
    }
    String::from_utf8(out).expect("UTF-8")
}

fn same_lines(case: &Path, file: &str, actual: &str) {
    let expected = std::fs::read_to_string(case.join(file)).expect(file);
    for (number, (expected, actual)) in expected.lines().zip(actual.lines()).enumerate() {
        assert_eq!(actual, expected, "{} line {}", case.join(file).display(), number + 1);
    }
    assert_eq!(actual.len(), expected.len(), "{}", case.join(file).display());
}

#[test]
fn the_golden_journals_read_as_the_java_tailer_read_them() {
    for case in cases() {
        // Neither read nor written by the tailer, so that running the tests never changes them
        let checkpoints = TempDir::new(&format!("corpus-{}", case.file_name().unwrap().to_string_lossy()));
        let collector = Collector::default();
        let options = ReassemblyOptions {
            max_age: Duration::from_secs(3650 * 24 * 3600),
            ..ReassemblyOptions::default()
        };
        let mut tailer = Tailer::open(
            &case.join("segments"),
            &checkpoints,
            collector.clone(),
            collector.clone(),
            options,
            Stop::default(),
        )
        .expect("a tailer");
        tailer.tick().expect("a tick");
        let told = collector.0.borrow();
        same_lines(&case, "expected.jsonl", &lines(&told.exchanges, Bodies::None));
        same_lines(
            &case,
            "expected-with-bodies.jsonl",
            &lines(
                &told.exchanges,
                Bodies::Inline {
                    request: true,
                    response: true,
                },
            ),
        );
        let report: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(case.join("expected-report.json")).expect("the report"))
                .expect("JSON");
        let actual = json!({"incomplete": told.incomplete, "integrity": told.integrity});
        assert_eq!(actual, report, "{}", case.display());
    }
}
