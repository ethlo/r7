//! `reaper.yaml`: which segments the reaper deletes, with Java's defaults, validation and messages.

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::bind::ConfigDuration;
use crate::human_units::format_duration;
use crate::load::{self, Environment};
use crate::problem::{ConfigError, ConfigProblem};
use crate::validation::{Validation, is_blank};

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ReaperConfig {
    journal_dir: Option<String>,
    ttl: Option<ConfigDuration>,
    tailers: Option<Vec<Option<String>>>,
    min_age: Option<ConfigDuration>,
    poll_interval: Option<ConfigDuration>,
}

impl ReaperConfig {
    pub fn journal_dir(&self) -> &str {
        self.journal_dir.as_deref().unwrap_or("/journals")
    }

    /// How long a segment is kept, whether it was read or not.
    pub fn ttl(&self) -> Duration {
        self.ttl.map_or(Duration::from_secs(7 * 24 * 60 * 60), |d| d.0)
    }

    /// The checkpoint directories of the tailers that must all be done with a segment before it is
    /// deleted ahead of its time.
    pub fn tailers(&self) -> impl Iterator<Item = &str> {
        self.tailers.iter().flatten().flatten().map(String::as_str)
    }

    /// How old a segment must be before it is deleted ahead of its time.
    pub fn min_age(&self) -> Duration {
        self.min_age.map_or(Duration::from_secs(60 * 60), |d| d.0)
    }

    pub fn poll_interval(&self) -> Duration {
        self.poll_interval.map_or(Duration::from_secs(60), |d| d.0)
    }

    /// Every problem with the settings, in the order Java's `validate` finds them.
    pub fn validate(&self) -> Vec<ConfigProblem> {
        let mut problems = Vec::new();
        let mut v = Validation::new(&mut problems);
        if self.journal_dir.as_deref().is_some_and(is_blank) {
            v.field_error("journal_dir", "must not be blank");
        }
        positive(&mut v, "ttl", self.ttl());
        for tailer in self.tailers.iter().flatten() {
            if tailer.as_deref().is_none_or(is_blank) {
                v.field_error("tailers", "must not contain a blank entry");
            }
        }
        positive(&mut v, "poll_interval", self.poll_interval());
        problems
    }

    /// The settings with every default filled in.
    pub fn effective(&self) -> Value {
        json!({
            "journal_dir": self.journal_dir(),
            "ttl": format_duration(self.ttl()),
            "tailers": self.tailers().collect::<Vec<_>>(),
            "min_age": format_duration(self.min_age()),
            "poll_interval": format_duration(self.poll_interval()),
        })
    }
}

fn positive(v: &mut Validation, field: &str, duration: Duration) {
    if duration.is_zero() {
        v.field_error(field, format!("must be positive, was {}", format_duration(duration)));
    }
}

/// Reads `reaper.yaml` at `file`, or the defaults when `text` is `None` (no file).
pub fn load(file: &Path, text: Option<&str>, env: Environment) -> Result<ReaperConfig, ConfigError> {
    load::load(file, text, env, ReaperConfig::validate)
}

/// The settings in the file `REAPER_CONFIG` names, or `reaper.yaml` in the working directory, or the
/// defaults without that file.
pub fn find(env: Environment) -> Result<ReaperConfig, ConfigError> {
    load::load_optional(env, "REAPER_CONFIG", "reaper.yaml", ReaperConfig::validate)
}
