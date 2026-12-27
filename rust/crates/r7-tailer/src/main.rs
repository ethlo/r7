//! The r7 tailer: reads the gateway's journal and writes WARC files, JSON lines and body files, as
//! `tailer.yaml` says.

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

use r7_config::{logging, tailer};
use r7_tailer::app;
use r7_tailer::tailer::Stop;
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> ExitCode {
    match run() {
        // 128 and the signal's number, as a shell and Java have it
        Ok(signal) => ExitCode::from(u8::try_from(128 + signal).unwrap_or(1)),
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

/// Runs until SIGTERM or SIGINT, and says which it was.
fn run() -> Result<i32, String> {
    // Lossy: a file named by a value that is not UTF-8 is then not found
    let env = |name: &str| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned());
    logging::start(&env)?;
    let config = tailer::find(&env).map_err(|e| e.to_string())?;

    // Before anything is opened: a signal nobody waits for ends the process at once
    let stop = Stop::default();
    let signalled = Arc::new(AtomicI32::new(0));
    let mut signals = Signals::new([SIGTERM, SIGINT]).map_err(|e| format!("cannot listen for signals: {e}"))?;
    let (stopping, first) = (stop.clone(), signalled.clone());
    std::thread::Builder::new()
        .name("r7-tailer-signals".to_owned())
        .spawn(move || {
            for signal in signals.forever() {
                let _ = first.compare_exchange(0, signal, Ordering::Relaxed, Ordering::Relaxed);
                stopping.stop();
            }
        })
        .map_err(|e| format!("cannot start a thread: {e}"))?;

    app::run(&config, &stop).map_err(|e| e.to_string())?;
    Ok(signalled.load(Ordering::Relaxed))
}
