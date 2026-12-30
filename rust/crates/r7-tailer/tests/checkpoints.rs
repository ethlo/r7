//! `compat/checkpoints`: the checkpoint file the Java tailer leaves is the one this tailer leaves,
//! and carries on from. And what is on disk before it is written.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use common::*;
use r7_journal::progress::{FILE_NAME, parse_properties};
use r7_tailer::tailer::Stop;

/// The entries, and the ids of the open exchanges, whose order means nothing. The start of the open
/// ones is without its sequence, which may be that of any that began in the batch.
fn entries(file: &Path) -> (BTreeMap<String, String>, BTreeSet<String>) {
    let mut entries = parse_properties(&std::fs::read(file).expect("read")).expect("valid");
    let ids = entries
        .extract_if(.., |key, _| key.starts_with("open.0."))
        .map(|(_, id)| id)
        .collect();
    let start = entries.get_mut("open.0").expect("exchanges are open");
    start.truncate(start.rfind(':').expect("a sequence"));
    (entries.into_iter().collect(), ids)
}

fn read(dir: &Path, refuse: &[&str]) -> String {
    let (mut tailer, told) = tailer_with(dir, options(), Stop::default());
    told.borrow_mut().refuse = refuse.iter().map(|id| (*id).to_owned()).collect();
    tailer.tick().expect("a tick");
    tailer.shutdown();
    let told = told.borrow();
    assert!(told.incomplete.is_empty() && told.integrity.is_empty());
    let line = |e: &r7_tailer::exchange::Exchange| {
        let body = e.request_body.fragments.concat();
        format!("{}: {}\n", e.request_id, String::from_utf8_lossy(&body))
    };
    told.exchanges.iter().map(line).collect()
}

#[test]
fn a_tailer_carries_on_from_the_checkpoints_of_the_other() {
    for name in ["codec0", "codec2"] {
        let case = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../compat/checkpoints")
            .join(name);
        let expected = |file: &str| std::fs::read_to_string(case.join(file)).expect(file);
        let [first, second] = segments(&case.join("segments"), ".r7f")
            .try_into()
            .expect("two segments");
        let dir = TempDir::new(&format!("checkpoints-{name}"));
        let add = |segment: &Path| {
            std::fs::copy(segment, dir.join(segment.file_name().expect("named"))).expect("copied");
        };

        add(&first);
        assert_eq!(read(&dir, &["refused"]), expected("expected-before.txt"));
        let golden = case.join("checkpoints.properties");
        assert_eq!(entries(&dir.join(FILE_NAME)), entries(&golden));

        std::fs::copy(golden, dir.join(FILE_NAME)).expect("copied");
        add(&second);
        assert_eq!(read(&dir, &[]), expected("expected-after.txt"));
    }
}

/// What a checkpoint covers is never read again, so after a power loss it must be in the outputs.
#[test]
fn checkpoints_are_written_only_once_what_they_cover_is_on_disk() {
    let dir = TempDir::new("synced-first");
    let journal = journal(&dir, 1);
    whole(&journal, "a");
    journal.flush().expect("placed");
    let (mut tailer, told) = tailer(&dir);
    told.borrow_mut().refuse_sync = true;
    assert!(tailer.tick().expect("a tick").unsaved);
    assert_eq!(told.borrow().delivered(), ["a"]);
    assert!(!dir.join(FILE_NAME).exists());
    told.borrow_mut().refuse_sync = false;
    assert!(!tailer.tick().expect("a tick").unsaved);
    assert_eq!(told.borrow().synced, 1);
    assert!(dir.join(FILE_NAME).exists());
}
