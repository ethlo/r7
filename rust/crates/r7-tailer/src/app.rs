//! The tailer as a program, `r7 tail`: the outputs its settings ask for, and reading until it is
//! stopped.

use std::io;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

use r7_config::tailer::{self as config, Exchanges, Files, Output, TailerConfig};
use r7_config::{load::Environment, logging};
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use crate::bodies::BodyFiles;
use crate::integrity::{Integrity, Logged};
use crate::json::LineOutput;
use crate::outputs::{LineBodies, LineFiles, Lines, Outputs};
use crate::reassembly::ReassemblyOptions;
use crate::rolling::Rollover;
use crate::stdout::Stdout;
use crate::tailer::{Stop, Tailer};
use crate::warc::{WarcOptions, WarcWriter};

/// Runs as `tailer.yaml` says until SIGTERM or SIGINT, and says which it was.
pub fn main(env: Environment) -> Result<i32, String> {
    logging::start(env)?;
    let config = config::find(env).map_err(|e| e.to_string())?;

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

    run(&config, &stop).map_err(|e| e.to_string())?;
    Ok(signalled.load(Ordering::Relaxed))
}

/// Opens the outputs, which finishes files an earlier run left open.
pub fn outputs(config: &TailerConfig, stop: &Stop) -> io::Result<Outputs> {
    let (warc, json) = (config.warc(), config.json());
    let archive = if warc.enabled() {
        let options = WarcOptions {
            level: warc.zstd_level(),
            bodies: warc.bodies(),
            index: warc.cdxj_index(),
            remembered: remembered(warc.dedup_cache_entries()),
        };
        Some(WarcWriter::new(rollover(warc.files()), &options)?)
    } else {
        None
    };
    let lines = if json.enabled() {
        let to: Box<dyn LineOutput> = match json.output() {
            Output::Stdout => Box::new(Stdout::new(stop.clone())?),
            Output::File => Box::new(LineFiles::new(rollover(json.files()))?),
        };
        let bodies = match json.bodies() {
            config::Bodies::None => LineBodies::None,
            config::Bodies::Inline => LineBodies::Inline,
            config::Bodies::Files => {
                let bodies = json.body_files();
                let remembered = remembered(bodies.dedup_cache_entries());
                let files = BodyFiles::new(rollover(bodies.files()), bodies.zstd_level(), remembered)?;
                LineBodies::Files(Box::new(files))
            }
        };
        Some(Lines::new(to, bodies))
    } else {
        None
    };
    Ok(Outputs::new(archive, warc.exchanges() == Exchanges::WithBody, lines))
}

fn rollover(files: Files) -> Rollover {
    Rollover {
        directory: files.output_dir.into(),
        prefix: files.file_prefix,
        max_size: files.max_file_size,
        max_age: files.max_file_age,
    }
}

fn remembered(entries: i32) -> NonZeroUsize {
    let entries = usize::try_from(entries).ok().and_then(NonZeroUsize::new);
    entries.unwrap_or(NonZeroUsize::MIN)
}

/// Follows the journal until stopped, then writes the checkpoints and finishes the files. An error
/// is one of starting or of finishing: any other is told, and what failed is tried again.
pub fn run(config: &TailerConfig, stop: &Stop) -> io::Result<()> {
    let outputs = outputs(config, stop)?;
    let mut tailer = Tailer::open(
        Path::new(config.journal_dir()),
        Path::new(config.checkpoint_dir()),
        outputs,
        Logged,
        ReassemblyOptions::default(),
        stop.clone(),
    )?;
    tracing::info!("{}", describe(config));
    follow(&mut tailer, config, stop);
    // The checkpoints first: they are of what is in the files, finished or not
    tailer.shutdown();
    tailer.listener_mut().close()
}

fn follow<I: Integrity>(tailer: &mut Tailer<Outputs, I>, config: &TailerConfig, stop: &Stop) {
    while !stop.is_stopped() {
        let mut failing = match tailer.tick() {
            Ok(tick) => tick.stalled || tick.unsaved,
            Err(e) => {
                tracing::error!("Could not read all of the journal in {}: {e}", config.journal_dir());
                true
            }
        };
        // Also after an error: an exchange that keeps failing does not keep the files of those
        // before it from being finished
        if let Err(e) = tailer.listener_mut().roll_if_due() {
            tracing::error!("Could not finish an output file: {e}");
            failing = true;
        }
        // Not as soon as the gateway writes more, which would fail and say so at its pace
        if failing {
            stop.sleep(config.poll_interval());
        } else {
            tailer.wait_for_news(config.poll_interval());
        }
    }
}

fn describe(config: &TailerConfig) -> String {
    let (warc, json) = (config.warc(), config.json());
    let archive = match (warc.enabled(), warc.exchanges()) {
        (false, _) => "none".to_owned(),
        (true, Exchanges::All) => format!("every exchange, in {}", warc.files().output_dir),
        (true, Exchanges::WithBody) => format!("exchanges with a body, in {}", warc.files().output_dir),
    };
    let lines = match (json.enabled(), json.output()) {
        (false, _) => "none".to_owned(),
        (true, Output::Stdout) => "to standard output".to_owned(),
        (true, Output::File) => format!("in {}", json.files().output_dir),
    };
    let bodies = match json.bodies() {
        _ if !json.enabled() => String::new(),
        config::Bodies::None => String::new(),
        config::Bodies::Inline => ", with bodies".to_owned(),
        config::Bodies::Files => format!(", with bodies in {}", json.body_files().files().output_dir),
    };
    format!(
        "Reading the journal in {} (checkpoints in {}). WARC files: {archive}. JSON lines: {lines}{bodies}",
        config.journal_dir(),
        config.checkpoint_dir()
    )
}
