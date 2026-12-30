//! What a running r7 process says of itself: a line on standard error for each message, with its
//! time in UTC, its level and the part of the program that says it. A thread of its own writes them
//! ([`LogQueue`]), and the end of the process waits for it a while ([`FlushAtEnd`], [`say`]).

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Write};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use jiff::Timestamp;
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::log_queue::LogQueue;
use crate::paced::Paced;

/// The variable that says what is logged: a level, or levels by part, as in
/// `info,r7_tailer=debug`.
pub const VARIABLE: &str = "R7_LOG";

static QUEUE: OnceLock<LogQueue> = OnceLock::new();

struct Utc;

impl FormatTime for Utc {
    fn format_time(&self, to: &mut Writer<'_>) -> fmt::Result {
        write!(to, "{:.3}", Timestamp::now())
    }
}

/// Keeps what a message holds from passing for a line of its own: what follows a line break in
/// it is indented, which no line's start is, and other control characters are written out, as are
/// the line breaks only some readers know.
struct Tidy<W>(W);

impl<W: Write> Write for Tidy<W> {
    /// Called once for each message, line break and all.
    fn write(&mut self, message: &[u8]) -> io::Result<usize> {
        let text = message.strip_suffix(b"\n").unwrap_or(message);
        if text.iter().all(|&byte| byte == b' ' || byte.is_ascii_graphic()) {
            return self.0.write_all(message).map(|()| message.len());
        }
        let mut tidy = String::with_capacity(message.len() + 32);
        for c in String::from_utf8_lossy(text).chars() {
            match c {
                '\n' => tidy.push_str("\n    "),
                '\t' => tidy.push(c),
                c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => {
                    tidy.extend(c.escape_unicode());
                }
                c => tidy.push(c),
            }
        }
        tidy.push('\n');
        self.0.write_all(tidy.as_bytes()).map(|()| message.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Whether the levels can be read, without starting anything: `Err` as [`start`] gives it.
pub fn check(env: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
    levels(env(VARIABLE).as_deref()).map(drop)
}

/// Starts the logging of this process. `Err` for levels that cannot be read.
pub fn start(env: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
    let levels = levels(env(VARIABLE).as_deref())?;
    let queue = LogQueue::start(io::stderr()).map_err(|e| format!("cannot start a thread: {e}"))?;
    let writer = queue.clone();
    let lines = tracing_subscriber::fmt::layer()
        .with_writer(move || Tidy(writer.clone()))
        .with_ansi(false)
        .with_timer(Utc)
        // Nor does a standard error that is gone end the process
        .log_internal_errors(false);
    tracing_subscriber::registry()
        .with(lines)
        .with(levels)
        .try_init()
        .map_err(|e| format!("cannot log: {e}"))?;
    let _ = QUEUE.set(queue);
    // A panic is a line as any other: its message is what the code that panicked made of it. One
    // that every request runs into says so once a second
    static PANICS: Mutex<BTreeMap<(String, u32), Paced>> = Mutex::new(BTreeMap::new());
    std::panic::set_hook(Box::new(|panic| {
        let place = panic
            .location()
            .map_or_else(Default::default, |at| (at.file().to_owned(), at.line()));
        let due = PANICS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(place)
            .or_default()
            .due();
        if let Some(left_out) = due {
            let thread = std::thread::current();
            tracing::error!("thread '{}' {panic}{left_out}", thread.name().unwrap_or("unnamed"));
        }
    }));
    if std::path::Path::new("logback.xml").exists() {
        tracing::warn!("logback.xml is not read; set the levels with {VARIABLE}");
    }
    Ok(())
}

/// How long the end of the process waits for standard error to take what is left: one that takes
/// nothing must not keep it from ending.
const AT_THE_END: Duration = Duration::from_secs(2);

/// Waits, when it goes, for what was logged to be written, also when a panic ends the process.
pub struct FlushAtEnd;

impl Drop for FlushAtEnd {
    fn drop(&mut self) {
        if let Some(queue) = QUEUE.get() {
            queue.flush(AT_THE_END);
        }
    }
}

/// Says why the process ends, as it is and after all that was logged. Before `start` there is
/// nothing to come after.
pub fn say(message: &str) {
    let Some(queue) = QUEUE.get() else {
        eprintln!("{message}");
        return;
    };
    // First, to have room for it
    queue.flush(AT_THE_END);
    let _ = queue.clone().write_all(format!("{message}\n").as_bytes());
    queue.flush(AT_THE_END);
}

fn levels(value: Option<&str>) -> Result<Targets, String> {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(Targets::new().with_default(LevelFilter::INFO)),
        Some(value) => {
            let refused = |e: &dyn fmt::Display| format!("{VARIABLE}={value} is not a level or a list of them: {e}");
            // A part named without a level would be a misspelled level that logs nothing else
            let mut rest = LevelFilter::INFO;
            for level in value.split(',').map(str::trim).filter(|d| !d.contains('=')) {
                rest = level.parse().map_err(|e| refused(&e))?;
            }
            let levels: Targets = value.parse().map_err(|e| refused(&e))?;
            Ok(levels.with_default(rest))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing::Level;

    #[test]
    fn a_message_cannot_pass_for_another_line() {
        let mut out = Vec::new();
        for message in [
            "plain\n",
            "one\ntwo\r\x1b[2J\tthree\n",
            "blåbær\u{85}a\u{2028}b\u{2029}c\n",
            "none",
        ] {
            assert_eq!(
                Tidy(&mut out).write(message.as_bytes()).expect("written"),
                message.len()
            );
        }
        let expected = "plain\none\n    two\\u{d}\\u{1b}[2J\tthree\nblåbær\\u{85}a\\u{2028}b\\u{2029}c\nnone";
        assert_eq!(String::from_utf8(out).expect("UTF-8"), expected);
    }

    #[test]
    fn levels_are_info_unless_set() {
        for (value, target, level, said) in [
            (None, "r7_server", Level::INFO, true),
            (Some(" "), "r7_server", Level::DEBUG, false),
            (Some("warn"), "r7_server", Level::INFO, false),
            (Some("info,r7_tailer=debug"), "r7_tailer::tailer", Level::DEBUG, true),
            (Some("info,r7_tailer=debug"), "r7_server", Level::DEBUG, false),
            (Some("r7_tailer=debug"), "r7_server", Level::INFO, true),
            (Some("r7_tailer=debug,error"), "r7_server", Level::INFO, false),
        ] {
            let levels = levels(value).expect("levels");
            assert_eq!(levels.would_enable(target, &level), said, "{value:?} {target} {level}");
        }
        for value in ["a=loud", "debgu", "info,r7_tailer"] {
            let refused = levels(Some(value)).expect_err("refused");
            assert!(refused.starts_with(&format!("R7_LOG={value} ")), "{refused}");
        }
    }
}
