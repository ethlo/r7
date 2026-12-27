//! The checked-in code is what flatc makes of the schema the Java journal is built from.

use std::path::Path;
use std::process::Command;

#[test]
fn the_generated_code_matches_the_schema() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let flatc = root.join("bin/flatc");
    let out = std::env::temp_dir().join(format!("r7-journal-fbs-{}", std::process::id()));
    let status = Command::new(&flatc)
        .arg("--rust")
        .arg("-o")
        .arg(&out)
        .arg(root.join("r7-journal-mmap/src/main/flatbuffers/journal.fbs"))
        .status()
        .expect("bin/flatc runs");
    assert!(status.success());
    let fresh = std::fs::read_to_string(out.join("journal_generated.rs")).expect("generated");
    let _ = std::fs::remove_dir_all(&out);
    let checked_in = include_str!("../src/journal_generated.rs");
    assert!(
        fresh == checked_in,
        "journal_generated.rs is stale: regenerate it from journal.fbs (see lib.rs)"
    );
}
