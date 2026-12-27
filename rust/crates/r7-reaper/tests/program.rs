//! The `r7-reaper` program.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};

fn directory(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("r7-reaper-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("journals")).expect("a directory");
    dir
}

fn command(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_r7-reaper"));
    command.current_dir(dir).env_clear().stderr(Stdio::piped());
    command
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn deletes_until_it_is_stopped() {
    let dir = directory("runs");
    std::fs::write(dir.join("reaper.yaml"), "journal_dir: journals\npoll_interval: 20ms\n").expect("written");
    let reaper = command(&dir).spawn().expect("started");
    // The second only once the first is gone: more than one sweep
    for sequence in 1..=2 {
        let segment = dir.join(format!("journals/shard-0-1000-{sequence}-1000-2000.r7f"));
        std::fs::write(&segment, "").expect("written");
        let started = Instant::now();
        while segment.exists() {
            assert!(started.elapsed() < Duration::from_secs(60), "not deleted");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    kill_process(Pid::from_child(&reaper), Signal::TERM).expect("signalled");
    let output = reaper.wait_with_output().expect("ended");
    assert_eq!(output.status.code(), Some(143));
    assert!(stderr(&output).contains("Deleted shard-0-1000-2-1000-2000.r7f: older than ttl"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_configuration_it_cannot_use_ends_it() {
    let dir = directory("refused");
    let named = command(&dir).env("REAPER_CONFIG", "own.yaml").output().expect("run");
    assert_eq!(named.status.code(), Some(1));
    let path = dir.join("own.yaml").display().to_string();
    let expected = format!(
        "REAPER_CONFIG names {path}, which is not a file. Create it, or leave REAPER_CONFIG unset to run on the built-in defaults.\n"
    );
    assert_eq!(stderr(&named), expected);

    std::fs::write(dir.join("own.yaml"), "ttl: 0s\n").expect("written");
    let invalid = command(&dir).env("REAPER_CONFIG", "own.yaml").output().expect("run");
    assert_eq!(invalid.status.code(), Some(1));
    assert_eq!(
        stderr(&invalid),
        "own.yaml:1:1: ttl: must be positive, was 0ms\nown.yaml: 1 error\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
