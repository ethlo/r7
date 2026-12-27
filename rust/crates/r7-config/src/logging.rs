//! What a running r7 process says of itself: a line on standard error for each message, with its
//! time in UTC, its level and the part of the program that says it.

use std::fmt;

use jiff::Timestamp;
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The variable that says what is logged: a level, or levels by part, as in
/// `info,r7_tailer=debug`.
pub const VARIABLE: &str = "R7_LOG";

struct Utc;

impl FormatTime for Utc {
    fn format_time(&self, to: &mut Writer<'_>) -> fmt::Result {
        write!(to, "{:.3}", Timestamp::now())
    }
}

/// Starts the logging of this process. `Err` for levels that cannot be read.
pub fn start(env: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
    let levels = levels(env(VARIABLE).as_deref())?;
    let lines = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_timer(Utc)
        // Nor does a standard error that is gone end the process
        .log_internal_errors(false);
    tracing_subscriber::registry()
        .with(lines)
        .with(levels)
        .try_init()
        .map_err(|e| format!("cannot log: {e}"))?;
    if std::path::Path::new("logback.xml").exists() {
        tracing::warn!("logback.xml is not read; set the levels with {VARIABLE}");
    }
    Ok(())
}

fn levels(value: Option<&str>) -> Result<Targets, String> {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(Targets::new().with_default(LevelFilter::INFO)),
        Some(value) => value
            .parse()
            .map_err(|e| format!("{VARIABLE}={value} is not a level or a list of them: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing::Level;

    #[test]
    fn levels_are_info_unless_set() {
        for (value, target, level, said) in [
            (None, "r7_server", Level::INFO, true),
            (Some(" "), "r7_server", Level::DEBUG, false),
            (Some("warn"), "r7_server", Level::INFO, false),
            (Some("info,r7_tailer=debug"), "r7_tailer::tailer", Level::DEBUG, true),
            (Some("info,r7_tailer=debug"), "r7_server", Level::DEBUG, false),
        ] {
            let levels = levels(value).expect("levels");
            assert_eq!(levels.would_enable(target, &level), said, "{value:?} {target} {level}");
        }
        assert!(
            levels(Some("a=loud"))
                .expect_err("refused")
                .starts_with("R7_LOG=a=loud")
        );
    }
}
