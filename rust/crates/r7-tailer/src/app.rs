//! The tailer as a program: the outputs its settings ask for, and reading until it is stopped.

use std::io;
use std::num::NonZeroUsize;
use std::path::Path;

use r7_config::ConfigError;
use r7_config::load::Environment;
use r7_config::tailer::{self as config, Exchanges, Files, Output, TailerConfig};

use crate::bodies::BodyFiles;
use crate::integrity::{Integrity, Logged};
use crate::json::LineOutput;
use crate::outputs::{LineBodies, LineFiles, Lines, Outputs};
use crate::reassembly::ReassemblyOptions;
use crate::rolling::Rollover;
use crate::stdout::Stdout;
use crate::tailer::{Stop, Tailer};
use crate::warc::{WarcOptions, WarcWriter};

const CONFIG_VARIABLE: &str = "TAILER_CONFIG";
const CONFIG_FILE: &str = "tailer.yaml";

/// The settings in the file `TAILER_CONFIG` names, or `tailer.yaml` in the working directory, or the
/// defaults without that file.
pub fn configuration(env: Environment) -> Result<TailerConfig, ConfigError> {
    let name = env(CONFIG_VARIABLE).unwrap_or_else(|| CONFIG_FILE.to_owned());
    let file = Path::new(&name);
    let text = match std::fs::read(file) {
        Ok(bytes) => Some(r7_config::yaml::decode(file, bytes)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            eprintln!("There is no {name}; the tailer runs with its defaults");
            None
        }
        Err(e) => return Err(ConfigError::message(format!("cannot read {name}: {e}"))),
    };
    config::load(file, text.as_deref(), env)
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
    eprintln!("{}", describe(config));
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
                eprintln!("Could not read all of the journal in {}: {e}", config.journal_dir());
                true
            }
        };
        // Also after an error: an exchange that keeps failing does not keep the files of those
        // before it from being finished
        if let Err(e) = tailer.listener_mut().roll_if_due() {
            eprintln!("Could not finish an output file: {e}");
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
