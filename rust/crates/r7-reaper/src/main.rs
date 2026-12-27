//! The r7 reaper: deletes journal segments as `reaper.yaml` says, until it is stopped.

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{SystemTime, UNIX_EPOCH};

use r7_config::logging;
use r7_config::reaper::{self, ReaperConfig};
use r7_reaper::Reaper;
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::flag::register_conditional_shutdown;

fn main() -> ExitCode {
    // Ends at once, with 128 and the signal's number: there is nothing to finish. Without a handler
    // the first process of a container ignores these signals.
    for signal in [SIGTERM, SIGINT] {
        if let Err(e) = register_conditional_shutdown(signal, 128 + signal, Arc::new(AtomicBool::new(true))) {
            eprintln!("cannot listen for signals: {e}");
            return ExitCode::FAILURE;
        }
    }
    // Lossy: a file named by a value that is not UTF-8 is then not found
    let env = |name: &str| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned());
    match logging::start(&env).and_then(|()| reaper::find(&env).map_err(|e| e.to_string())) {
        Ok(config) => run(&config),
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run(config: &ReaperConfig) -> ! {
    tracing::info!("{}", describe(config));
    let mut reaper = Reaper::new(config);
    loop {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        match reaper.sweep(i64::try_from(now.as_millis()).unwrap_or(i64::MAX)) {
            Ok(0) => {}
            Ok(deleted) => tracing::info!("Deleted {deleted} segments from {}", config.journal_dir()),
            Err(e) => tracing::error!("Could not read {}: {e}", config.journal_dir()),
        }
        std::thread::sleep(config.poll_interval());
    }
}

fn describe(config: &ReaperConfig) -> String {
    let settings = config.effective();
    let text = |name: &str| settings[name].as_str().unwrap_or_default().to_owned();
    let tailers: Vec<&str> = config.tailers().collect();
    let early = if tailers.is_empty() {
        String::new()
    } else {
        format!(
            ", or once {} old and done with by the tailers with checkpoints in {}",
            text("min_age"),
            tailers.join(" and ")
        )
    };
    format!(
        "Deleting the journal segments in {} older than {}{early}, checked every {}",
        config.journal_dir(),
        text("ttl"),
        text("poll_interval")
    )
}
