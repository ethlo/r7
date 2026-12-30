//! `tailer.yaml`: which journal the tailer reads and the files it writes, with Java's defaults,
//! validation and messages.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::bind::{ConfigDuration, DataSize};
use crate::human_units::{format_duration, format_size};
use crate::load::{self, Environment};
use crate::problem::{ConfigError, ConfigProblem};
use crate::validation::Validation;

/// The least a file may hold before the next one is begun.
pub const MIN_FILE_SIZE: u64 = 64 * 1024;
pub const MAX_ZSTD_LEVEL: i32 = 22;

const MB: u64 = 1024 * 1024;
const MAX_FILE_AGE: Duration = Duration::from_secs(15 * 60);
const FILE_PREFIX: &str = "r7";
const DEDUP_CACHE_ENTRIES: i32 = 100_000;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TailerConfig {
    journal_dir: Option<String>,
    checkpoint_dir: Option<String>,
    poll_interval: Option<ConfigDuration>,
    warc: Option<Warc>,
    json: Option<Json>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Warc {
    enabled: Option<bool>,
    exchanges: Option<Exchanges>,
    output_dir: Option<String>,
    file_prefix: Option<String>,
    max_file_size: Option<DataSize>,
    max_file_age: Option<ConfigDuration>,
    zstd_level: Option<i32>,
    dedup_cache_entries: Option<i32>,
    cdxj_index: Option<bool>,
    bodies: Option<bool>,
}

/// Which exchanges a WARC file holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Exchanges {
    All,
    #[default]
    WithBody,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Json {
    enabled: Option<bool>,
    output: Option<Output>,
    output_dir: Option<String>,
    file_prefix: Option<String>,
    max_file_size: Option<DataSize>,
    max_file_age: Option<ConfigDuration>,
    bodies: Option<Bodies>,
    body_files: Option<BodyFiles>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Output {
    #[default]
    Stdout,
    File,
}

/// Where the bodies of the exchanges in the lines are.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bodies {
    #[default]
    None,
    Inline,
    Files,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct BodyFiles {
    output_dir: Option<String>,
    file_prefix: Option<String>,
    max_file_size: Option<DataSize>,
    max_file_age: Option<ConfigDuration>,
    zstd_level: Option<i32>,
    dedup_cache_entries: Option<i32>,
}

/// When a file is sealed and the next begun, and what they are called.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Files {
    pub output_dir: String,
    pub file_prefix: String,
    pub max_file_size: u64,
    pub max_file_age: Duration,
}

impl Files {
    fn of(
        directory: (&Option<String>, &str),
        prefix: &Option<String>,
        size: (Option<DataSize>, u64),
        age: Option<ConfigDuration>,
    ) -> Files {
        Files {
            output_dir: directory.0.clone().unwrap_or_else(|| directory.1.to_owned()),
            file_prefix: prefix.clone().unwrap_or_else(|| FILE_PREFIX.to_owned()),
            max_file_size: size.0.map_or(size.1, |s| s.0),
            max_file_age: age.map_or(MAX_FILE_AGE, |a| a.0),
        }
    }

    fn validate(&self, v: &mut Validation) {
        v.not_blank("output_dir", Some(&self.output_dir));
        // The files go in `output_dir` itself: with a directory in it, none could be opened, and
        // the tailer would try the same record again for as long as it runs
        if self.file_prefix.contains(['/', '\0']) {
            v.invalid_text(
                "file_prefix",
                Some(&self.file_prefix),
                "must be the start of a file name, without '/'; set output_dir for the directory",
            );
        }
        if self.max_file_size < MIN_FILE_SIZE {
            let message = format!("must be at least {MIN_FILE_SIZE} bytes, but was {}", self.max_file_size);
            v.field_error("max_file_size", message);
        }
        positive(v, "max_file_age", self.max_file_age);
    }
}

fn positive(v: &mut Validation, field: &str, duration: Duration) {
    if duration.is_zero() {
        v.field_error(
            field,
            format!("must be positive, but was {}", format_duration(duration)),
        );
    }
}

fn compression(v: &mut Validation, level: i32, remembered: i32) {
    if !(1..=MAX_ZSTD_LEVEL).contains(&level) {
        let message = format!("must be between 1 and {MAX_ZSTD_LEVEL}, but was {level}");
        v.field_error("zstd_level", message);
    }
    v.require_positive_int("dedup_cache_entries", Some(remembered.into()));
}

impl TailerConfig {
    pub fn journal_dir(&self) -> &str {
        self.journal_dir.as_deref().unwrap_or("/journals")
    }

    pub fn checkpoint_dir(&self) -> &str {
        self.checkpoint_dir.as_deref().unwrap_or("/checkpoints")
    }

    pub fn poll_interval(&self) -> Duration {
        self.poll_interval.map_or(Duration::from_secs(1), |d| d.0)
    }

    pub fn warc(&self) -> Warc {
        self.warc.clone().unwrap_or_default()
    }

    pub fn json(&self) -> Json {
        self.json.clone().unwrap_or_default()
    }

    /// Every problem with the settings, in the order Java's `validate` finds them.
    pub fn validate(&self) -> Vec<ConfigProblem> {
        let mut problems = Vec::new();
        let mut v = Validation::new(&mut problems);
        let (warc, json) = (self.warc(), self.json());
        v.not_blank("journal_dir", Some(self.journal_dir()));
        v.not_blank("checkpoint_dir", Some(self.checkpoint_dir()));
        positive(&mut v, "poll_interval", self.poll_interval());
        warc.validate(&mut v.nested("warc"));
        json.validate(&mut v.nested("json"));
        if !warc.enabled() && !json.enabled() {
            v.field_error(
                "json.enabled",
                "at least one of warc and json must be enabled, or the tailer writes nothing",
            );
        }
        if json.enabled() && json.bodies() == Bodies::Files && warc.enabled() && warc.bodies() {
            // A body is stored once: the WARC records would hold every one, and the body files none
            v.field_error(
                "json.bodies",
                "files cannot be combined with a WARC output that stores bodies; set warc.bodies: false or warc.enabled: false",
            );
        }
        problems
    }

    /// The settings with every default filled in.
    pub fn effective(&self) -> Value {
        let (warc, json) = (self.warc(), self.json());
        let body_files = json.body_files();
        let exchanges = match warc.exchanges() {
            Exchanges::All => "all",
            Exchanges::WithBody => "with_body",
        };
        let output = match json.output() {
            Output::Stdout => "stdout",
            Output::File => "file",
        };
        let bodies = match json.bodies() {
            Bodies::None => "none",
            Bodies::Inline => "inline",
            Bodies::Files => "files",
        };
        let (warc_files, json_files, body) = (warc.files(), json.files(), body_files.files());
        json!({
            "journal_dir": self.journal_dir(),
            "checkpoint_dir": self.checkpoint_dir(),
            "poll_interval": format_duration(self.poll_interval()),
            "warc": {
                "enabled": warc.enabled(),
                "exchanges": exchanges,
                "output_dir": warc_files.output_dir,
                "file_prefix": warc_files.file_prefix,
                "max_file_size": format_size(warc_files.max_file_size),
                "max_file_age": format_duration(warc_files.max_file_age),
                "zstd_level": warc.zstd_level(),
                "dedup_cache_entries": warc.dedup_cache_entries(),
                "cdxj_index": warc.cdxj_index(),
                "bodies": warc.bodies(),
            },
            "json": {
                "enabled": json.enabled(),
                "output": output,
                "output_dir": json_files.output_dir,
                "file_prefix": json_files.file_prefix,
                "max_file_size": format_size(json_files.max_file_size),
                "max_file_age": format_duration(json_files.max_file_age),
                "bodies": bodies,
                "body_files": {
                    "output_dir": body.output_dir,
                    "file_prefix": body.file_prefix,
                    "max_file_size": format_size(body.max_file_size),
                    "max_file_age": format_duration(body.max_file_age),
                    "zstd_level": body_files.zstd_level(),
                    "dedup_cache_entries": body_files.dedup_cache_entries(),
                },
            },
        })
    }
}

impl Warc {
    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    pub fn exchanges(&self) -> Exchanges {
        self.exchanges.unwrap_or_default()
    }

    pub fn files(&self) -> Files {
        Files::of(
            (&self.output_dir, "/warc"),
            &self.file_prefix,
            (self.max_file_size, 1024 * MB),
            self.max_file_age,
        )
    }

    pub fn zstd_level(&self) -> i32 {
        self.zstd_level.unwrap_or(9)
    }

    pub fn dedup_cache_entries(&self) -> i32 {
        self.dedup_cache_entries.unwrap_or(DEDUP_CACHE_ENTRIES)
    }

    pub fn cdxj_index(&self) -> bool {
        self.cdxj_index.unwrap_or(false)
    }

    /// Whether the records hold the bodies.
    pub fn bodies(&self) -> bool {
        self.bodies.unwrap_or(true)
    }

    fn validate(&self, v: &mut Validation) {
        compression(v, self.zstd_level(), self.dedup_cache_entries());
        self.files().validate(v);
    }
}

impl Json {
    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    pub fn output(&self) -> Output {
        self.output.unwrap_or_default()
    }

    /// Used with [`Output::File`].
    pub fn files(&self) -> Files {
        Files::of(
            (&self.output_dir, "/json"),
            &self.file_prefix,
            (self.max_file_size, 256 * MB),
            self.max_file_age,
        )
    }

    pub fn bodies(&self) -> Bodies {
        self.bodies.unwrap_or_default()
    }

    /// Used with [`Bodies::Files`].
    pub fn body_files(&self) -> BodyFiles {
        self.body_files.clone().unwrap_or_default()
    }

    fn validate(&self, v: &mut Validation) {
        let about_files = self.output_dir.is_some()
            || self.file_prefix.is_some()
            || self.max_file_size.is_some()
            || self.max_file_age.is_some();
        if self.output() == Output::Stdout && about_files {
            v.field_error(
                "output",
                "output_dir, file_prefix, max_file_size and max_file_age apply only to output: file",
            );
        }
        self.files().validate(v);
        if self.body_files.is_some() && self.bodies() != Bodies::Files {
            v.field_error("body_files", "applies only to bodies: files");
        }
        self.body_files().validate(&mut v.nested("body_files"));
    }
}

impl BodyFiles {
    pub fn files(&self) -> Files {
        Files::of(
            (&self.output_dir, "/bodies"),
            &self.file_prefix,
            (self.max_file_size, 1024 * MB),
            self.max_file_age,
        )
    }

    pub fn zstd_level(&self) -> i32 {
        self.zstd_level.unwrap_or(3)
    }

    pub fn dedup_cache_entries(&self) -> i32 {
        self.dedup_cache_entries.unwrap_or(DEDUP_CACHE_ENTRIES)
    }

    fn validate(&self, v: &mut Validation) {
        compression(v, self.zstd_level(), self.dedup_cache_entries());
        self.files().validate(v);
    }
}

/// Reads `tailer.yaml` at `file`, or the defaults when `text` is `None` (no file).
pub fn load(file: &Path, text: Option<&str>, env: Environment) -> Result<TailerConfig, ConfigError> {
    load::load(file, text, env, TailerConfig::validate)
}

/// The settings in the file `R7_TAILER_CONFIG` names, or `tailer.yaml` in the working directory, or the
/// defaults without that file.
pub fn find(env: Environment) -> Result<TailerConfig, ConfigError> {
    read(env).map(|(config, ..)| config)
}

/// What `r7 tail --validate-only` says of settings that [`find`] reads.
pub fn check(env: Environment) -> Result<String, ConfigError> {
    let (_, file, there) = read(env)?;
    Ok(if there {
        format!("{} OK", file.display())
    } else {
        format!("The built-in defaults OK (no {})", file.display())
    })
}

fn read(env: Environment) -> Result<(TailerConfig, PathBuf, bool), ConfigError> {
    let named = |variable| env(variable).is_some_and(|file| !file.trim().is_empty());
    if named("TAILER_CONFIG") && !named("R7_TAILER_CONFIG") {
        // Left out unseen, the tailer would run on the defaults
        return Err(ConfigError::message(
            "TAILER_CONFIG is now R7_TAILER_CONFIG. Rename the variable.",
        ));
    }
    load::load_optional(env, "R7_TAILER_CONFIG", "tailer.yaml", TailerConfig::validate)
}
