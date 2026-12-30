//! `compat/checkpoints`: a tailer carries on from the checkpoint file of beta.5 and earlier, and
//! writes the same down in its own.

mod common;

use std::path::Path;

use common::*;
use r7_journal::progress::{Checkpoints, FILE_NAME};
use r7_tailer::tailer::Stop;

/// Without the sequence the open exchanges begin with, which may be that of any that began in the
/// batch.
fn checkpoints(bytes: &[u8]) -> Checkpoints {
    let mut checkpoints = Checkpoints::parse(bytes).expect("valid");
    let open = checkpoints.shards.get_mut(&0).and_then(|shard| shard.open.as_mut());
    open.expect("exchanges are open").sequence = 0;
    checkpoints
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
fn a_tailer_carries_on_from_a_checkpoint_file_of_before_version_1() {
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
        let bytes = |file: &Path| std::fs::read(file).expect("read");
        assert_eq!(checkpoints(&bytes(&dir.join(FILE_NAME))), checkpoints(&bytes(&golden)));

        std::fs::copy(golden, dir.join(FILE_NAME)).expect("copied");
        add(&second);
        assert_eq!(read(&dir, &[]), expected("expected-after.txt"));
    }
}
