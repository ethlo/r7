//! `server.yaml`: the gateway's listeners, limits, upstream pool and journal storage, with Java's
//! defaults, validation and messages, and the effective configuration the management view shows.

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::bind::{ConfigDuration, DataSize, bind};
use crate::cidr::CidrRange;
use crate::human_units::{format_duration, format_size};
use crate::problem::{ConfigError, ConfigProblem};
use crate::source::{Source, interpolate_document};
use crate::yaml::parse;

/// Variables the process reads, as a function so a caller can hold them fixed.
pub type Environment<'a> = &'a dyn Fn(&str) -> Option<String>;

const MANAGEMENT_HOST_VARIABLE: &str = "R7_MANAGEMENT_HOST";
const WORK_DIR_VARIABLE: &str = "R7_JOURNAL_DIR";
const FINGERPRINT_KEY_VARIABLE: &str = "R7_FINGERPRINT_KEY";

/// The longest input a configured regular expression is budgeted for (Java's `RegexBudget`).
pub const MAX_REGEX_INPUT_LENGTH: u64 = 62_500;
/// The shortest fingerprint key (Java's `Fingerprint.MIN_KEY_LENGTH`).
pub const MIN_FINGERPRINT_KEY_LENGTH: usize = 32;
/// Journal segment bounds (Java's `R7fJournalProvider`).
pub const MIN_SEGMENT_SIZE: u64 = 64 * 1024;
pub const SEGMENT_SIZE_MULTIPLE: u64 = 32 * 1024;
pub const MAX_SEGMENT_SIZE: u64 = (i32::MAX as u64) / SEGMENT_SIZE_MULTIPLE * SEGMENT_SIZE_MULTIPLE;
pub const MIN_COMPRESSION_LEVEL: i32 = 1;
pub const MAX_COMPRESSION_LEVEL: i32 = 19;
/// A duration that is handed on as an `int` of milliseconds can be no longer.
pub const MAX_INT_MILLIS: Duration = Duration::from_millis(i32::MAX as u64);

pub const COMPRESSION_ZSTD: &str = "zstd";
pub const COMPRESSION_NONE: &str = "none";

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ServerConfig {
    pub server: Option<ServerCore>,
    pub management: Option<Management>,
    pub http: Option<Http>,
    pub proxy: Option<Proxy>,
    pub limits: Option<Limits>,
    pub storage: Option<Storage>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ServerCore {
    pub host: Option<String>,
    pub port: Option<i32>,
    pub max_connections: Option<i32>,
    pub idle_timeout: Option<ConfigDuration>,
    pub backlog: Option<i32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Management {
    pub host: Option<String>,
    pub port: Option<i32>,
    pub request_parse_timeout: Option<ConfigDuration>,
    pub idle_timeout: Option<ConfigDuration>,
    pub max_connections: Option<i32>,
    pub allowed_hosts: Option<Vec<Option<String>>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Http {
    pub enable_http2: Option<bool>,
    pub request_parse_timeout: Option<ConfigDuration>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Proxy {
    pub max_connections_per_target: Option<i32>,
    pub max_queue_size: Option<i32>,
    pub max_request_time: Option<ConfigDuration>,
    pub ttl: Option<ConfigDuration>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Limits {
    pub max_header_size: Option<DataSize>,
    pub max_header_count: Option<i32>,
    pub max_entity_size: Option<DataSize>,
    pub trusted_proxies: Option<Vec<Option<String>>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Storage {
    pub work_dir: Option<String>,
    pub shard_count: Option<i32>,
    pub shard_size: Option<DataSize>,
    pub pre_fault: Option<bool>,
    pub journal_security: Option<JournalSecurity>,
    pub compression: Option<String>,
    pub compression_level: Option<i32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct JournalSecurity {
    pub additional_safe_request_headers: Option<Vec<Option<String>>>,
    pub additional_safe_response_headers: Option<Vec<Option<String>>>,
    pub safe_request_headers: Option<Vec<Option<String>>>,
    pub safe_response_headers: Option<Vec<Option<String>>>,
    pub fingerprint_key: Option<String>,
    pub safe_query_parameters: Option<Vec<Option<String>>>,
    pub safe_query_parameters_case_sensitive: Option<bool>,
}

fn list(value: &Option<Vec<Option<String>>>) -> &[Option<String>] {
    value.as_deref().unwrap_or_default()
}

fn duration(value: Option<ConfigDuration>, default: Duration) -> Duration {
    value.map_or(default, |d| d.0)
}

/// Java's `String.isBlank`: nothing but whitespace.
fn is_blank(text: &str) -> bool {
    text.chars().all(char::is_whitespace)
}

fn from_environment(env: Environment, name: &str) -> Option<String> {
    env(name).filter(|v| !is_blank(v))
}

impl ServerConfig {
    pub fn server(&self) -> ServerCore {
        self.server.clone().unwrap_or_default()
    }

    pub fn management(&self) -> Management {
        self.management.clone().unwrap_or_default()
    }

    pub fn http(&self) -> Http {
        self.http.clone().unwrap_or_default()
    }

    pub fn proxy(&self) -> Proxy {
        self.proxy.clone().unwrap_or_default()
    }

    pub fn limits(&self) -> Limits {
        self.limits.clone().unwrap_or_default()
    }

    pub fn storage(&self) -> Storage {
        self.storage.clone().unwrap_or_default()
    }

    /// Every problem with the settings, in the order Java's `validate` finds them.
    pub fn validate(&self, env: Environment) -> Vec<ConfigProblem> {
        let mut v = Validation::default();
        self.server().validate(&mut v.nested("server"));
        self.management().validate(&mut v.nested("management"));
        self.http().validate(&mut v.nested("http"));
        self.proxy().validate(&mut v.nested("proxy"));
        self.limits().validate(&mut v.nested("limits"));
        self.storage().validate(&mut v.nested("storage"), env);
        v.problems
    }

    /// The settings with every default filled in, as the management view's JSON shows them.
    /// The fingerprint key is never shown.
    pub fn effective(&self, env: Environment, cpus: usize) -> Value {
        let server = self.server();
        let management = self.management();
        let http = self.http();
        let proxy = self.proxy();
        let limits = self.limits();
        let storage = self.storage();
        let security = storage.journal_security();
        json!({
            "server": {
                "host": server.host(),
                "port": server.port(),
                "max_connections": server.max_connections(),
                "idle_timeout": format_duration(server.idle_timeout()),
                "backlog": server.backlog(),
            },
            "management": {
                "host": management.host(env),
                "port": management.port(),
                "request_parse_timeout": format_duration(management.request_parse_timeout()),
                "idle_timeout": format_duration(management.idle_timeout()),
                "max_connections": management.max_connections(),
                "allowed_hosts": list(&management.allowed_hosts),
            },
            "http": {
                "enable_http2": http.enable_http2(),
                "request_parse_timeout": format_duration(http.request_parse_timeout()),
            },
            "proxy": {
                "max_connections_per_target": proxy.max_connections_per_target(),
                "max_queue_size": proxy.max_queue_size(),
                "max_request_time": format_duration(proxy.max_request_time()),
                "ttl": format_duration(proxy.ttl()),
            },
            "limits": {
                "max_header_size": format_size(limits.max_header_size()),
                "max_header_count": limits.max_header_count(),
                "max_entity_size": format_size(limits.max_entity_size()),
                "trusted_proxies": list(&limits.trusted_proxies),
            },
            "storage": {
                "work_dir": storage.work_dir(env),
                "shard_count": storage.shard_count(cpus),
                "shard_size": format_size(storage.shard_size()),
                "pre_fault": storage.pre_fault(),
                "journal_security": {
                    "additional_safe_request_headers": list(&security.additional_safe_request_headers),
                    "additional_safe_response_headers": list(&security.additional_safe_response_headers),
                    "safe_request_headers": list(&security.safe_request_headers),
                    "safe_response_headers": list(&security.safe_response_headers),
                    "safe_query_parameters": list(&security.safe_query_parameters),
                    "safe_query_parameters_case_sensitive": security.safe_query_parameters_case_sensitive(),
                },
                "compression": storage.compression(),
                "compression_level": storage.compression_level(),
            },
        })
    }
}

impl ServerCore {
    pub fn host(&self) -> String {
        self.host.clone().unwrap_or_else(|| "0.0.0.0".to_owned())
    }

    pub fn port(&self) -> i32 {
        self.port.unwrap_or(8888)
    }

    pub fn max_connections(&self) -> i32 {
        self.max_connections.unwrap_or(20_000)
    }

    pub fn idle_timeout(&self) -> Duration {
        duration(self.idle_timeout, Duration::from_secs(30))
    }

    pub fn backlog(&self) -> i32 {
        self.backlog.unwrap_or(1000)
    }

    fn validate(&self, v: &mut Nested<'_>) {
        if !(1..=65535).contains(&self.port()) {
            v.error("port", "must be between 1 and 65535");
        }
        v.require_positive("max_connections", self.max_connections());
        v.require_positive_duration("idle_timeout", self.idle_timeout(), MAX_INT_MILLIS);
        v.require_positive("backlog", self.backlog());
    }
}

impl Management {
    /// `R7_MANAGEMENT_HOST`, when set, is the default; an explicit host takes precedence.
    pub fn host(&self, env: Environment) -> String {
        self.host.clone().unwrap_or_else(|| {
            from_environment(env, MANAGEMENT_HOST_VARIABLE)
                .map_or_else(|| "127.0.0.1".to_owned(), |h| java_strip(&h).to_owned())
        })
    }

    pub fn port(&self) -> i32 {
        self.port.unwrap_or(18888)
    }

    pub fn request_parse_timeout(&self) -> Duration {
        duration(self.request_parse_timeout, Duration::from_secs(2))
    }

    pub fn idle_timeout(&self) -> Duration {
        duration(self.idle_timeout, Duration::from_secs(30))
    }

    pub fn max_connections(&self) -> i32 {
        self.max_connections.unwrap_or(64)
    }

    fn validate(&self, v: &mut Nested<'_>) {
        if !(1..=65535).contains(&self.port()) {
            v.error("port", "must be between 1 and 65535");
        }
        v.require_positive_duration("request_parse_timeout", self.request_parse_timeout(), MAX_INT_MILLIS);
        v.require_positive_duration("idle_timeout", self.idle_timeout(), MAX_INT_MILLIS);
        v.require_positive("max_connections", self.max_connections());
        for host in list(&self.allowed_hosts) {
            v.not_blank("allowed_hosts", host.as_deref());
        }
    }
}

impl Http {
    pub fn enable_http2(&self) -> bool {
        self.enable_http2.unwrap_or(false)
    }

    pub fn request_parse_timeout(&self) -> Duration {
        duration(self.request_parse_timeout, Duration::from_secs(2))
    }

    fn validate(&self, v: &mut Nested<'_>) {
        v.fits_int_millis("request_parse_timeout", self.request_parse_timeout());
    }
}

impl Proxy {
    pub fn max_connections_per_target(&self) -> i32 {
        self.max_connections_per_target.unwrap_or(4096)
    }

    pub fn max_queue_size(&self) -> i32 {
        self.max_queue_size.unwrap_or(1000)
    }

    pub fn max_request_time(&self) -> Duration {
        duration(self.max_request_time, Duration::from_secs(60))
    }

    pub fn ttl(&self) -> Duration {
        duration(self.ttl, Duration::from_secs(30))
    }

    fn validate(&self, v: &mut Nested<'_>) {
        if self.max_connections_per_target() < 1 {
            v.error("max_connections_per_target", "must be >= 1");
        }
        v.fits_int_millis("max_request_time", self.max_request_time());
        v.fits_int_millis("ttl", self.ttl());
    }
}

impl Limits {
    pub fn max_header_size(&self) -> u64 {
        self.max_header_size.map_or(8 * 1024, |s| s.0)
    }

    pub fn max_header_count(&self) -> i32 {
        self.max_header_count.unwrap_or(50)
    }

    pub fn max_entity_size(&self) -> u64 {
        self.max_entity_size.map_or(2 * 1024 * 1024, |s| s.0)
    }

    fn validate(&self, v: &mut Nested<'_>) {
        if self.max_header_size() < 1024 {
            v.error("max_header_size", "must be >= 1024 bytes");
        }
        if self.max_header_size() > MAX_REGEX_INPUT_LENGTH {
            v.error(
                "max_header_size",
                format!(
                    "must be <= {MAX_REGEX_INPUT_LENGTH} bytes, the longest input configured regular expressions are budgeted for"
                ),
            );
        }
        if self.max_entity_size() < 1024 {
            v.error("max_entity_size", "must be >= 1KB");
        }
        if self.max_header_count() < 1 {
            v.error("max_header_count", "must be >= 1");
        }
        for cidr in list(&self.trusted_proxies) {
            if let Err(message) = CidrRange::parse(cidr.as_deref().unwrap_or_default()) {
                v.error("trusted_proxies", message);
            }
        }
    }
}

impl Storage {
    /// `R7_JOURNAL_DIR`, when set, is the default; an explicit `work_dir` takes precedence.
    pub fn work_dir(&self, env: Environment) -> String {
        self.work_dir.clone().unwrap_or_else(|| {
            from_environment(env, WORK_DIR_VARIABLE)
                .map_or_else(|| "journals".to_owned(), |d| java_strip(&d).to_owned())
        })
    }

    /// One shard per CPU by default, rounded down to a power of two, from 2 to 16.
    pub fn shard_count(&self, cpus: usize) -> i32 {
        self.shard_count.unwrap_or_else(|| {
            let cpus = i32::try_from(cpus).unwrap_or(i32::MAX).max(2);
            highest_one_bit(cpus).min(16)
        })
    }

    pub fn shard_size(&self) -> u64 {
        self.shard_size.map_or(200 * 1024 * 1024, |s| s.0)
    }

    pub fn pre_fault(&self) -> bool {
        self.pre_fault.unwrap_or(false)
    }

    pub fn journal_security(&self) -> JournalSecurity {
        self.journal_security.clone().unwrap_or_default()
    }

    /// zstd unless set; as written otherwise, trimmed and in lower case.
    pub fn compression(&self) -> String {
        self.compression
            .as_deref()
            .map_or_else(|| COMPRESSION_ZSTD.to_owned(), |c| java_trim(c).to_lowercase())
    }

    pub fn compression_level(&self) -> i32 {
        self.compression_level.unwrap_or(1)
    }

    /// The zstd level the journal writes with, or 0 for none.
    pub fn journal_compression_level(&self) -> i32 {
        if self.compression() == COMPRESSION_ZSTD {
            self.compression_level()
        } else {
            0
        }
    }

    fn validate(&self, v: &mut Nested<'_>, env: Environment) {
        self.journal_security().validate(&mut v.nested("journal_security"), env);
        let compression = self.compression();
        if compression != COMPRESSION_ZSTD && compression != COMPRESSION_NONE {
            let written = self.compression.as_deref().unwrap_or("null");
            v.error(
                "compression",
                format!("must be '{COMPRESSION_ZSTD}' or '{COMPRESSION_NONE}', but was '{written}'"),
            );
        }
        let level = self.compression_level();
        if !(MIN_COMPRESSION_LEVEL..=MAX_COMPRESSION_LEVEL).contains(&level) {
            v.error(
                "compression_level",
                format!(
                    "must be from {MIN_COMPRESSION_LEVEL} to {MAX_COMPRESSION_LEVEL}, but was {level}. Level 1 is the default and the measured sweet spot; higher levels cost throughput for little gain."
                ),
            );
        }
        // Only an explicit count can be wrong: the default is a power of two from 2 to 16
        let shard_count = self.shard_count(2);
        if shard_count < 1 {
            v.error("shard_count", "must be >= 1");
        } else if shard_count & (shard_count - 1) != 0 {
            let highest = highest_one_bit(shard_count);
            let next = if highest >= 1 << 30 { highest } else { highest << 1 };
            v.error(
                "shard_count",
                format!(
                    "must be a power of two, but was {shard_count}. The nearest valid values are {highest} and {next}."
                ),
            );
        }
        let size = self.shard_size();
        if size < MIN_SEGMENT_SIZE {
            v.error(
                "shard_size",
                format!(
                    "must be at least {MIN_SEGMENT_SIZE} bytes, but was {size}. A segment has to hold the preamble plus at least one entry."
                ),
            );
        } else if size > MAX_SEGMENT_SIZE {
            v.error(
                "shard_size",
                format!("must not exceed {MAX_SEGMENT_SIZE} bytes, but was {size}. Readers address segment offsets with ints."),
            );
        } else if !size.is_multiple_of(SEGMENT_SIZE_MULTIPLE) {
            v.error(
                "shard_size",
                format!(
                    "must be a multiple of {SEGMENT_SIZE_MULTIPLE} bytes ({}KB), but was {size}. Journal segments are cut into blocks of that size.",
                    SEGMENT_SIZE_MULTIPLE / 1024
                ),
            );
        }
    }
}

impl JournalSecurity {
    /// The key as written, else `R7_FINGERPRINT_KEY` as it is (never stripped: the same secret
    /// must give the same fingerprints both ways), else none.
    pub fn fingerprint_key(&self, env: Environment) -> Option<String> {
        match &self.fingerprint_key {
            Some(key) if !key.is_empty() => Some(key.clone()),
            _ => from_environment(env, FINGERPRINT_KEY_VARIABLE),
        }
    }

    pub fn safe_query_parameters_case_sensitive(&self) -> bool {
        self.safe_query_parameters_case_sensitive.unwrap_or(false)
    }

    fn validate(&self, v: &mut Nested<'_>, env: Environment) {
        match self.fingerprint_key(env) {
            None => v.error(
                "fingerprint_key",
                format!(
                    "is required: it keys the fingerprint r7 writes in place of every redacted header and query parameter value. Set it, or the {FINGERPRINT_KEY_VARIABLE} environment variable, to at least {MIN_FINGERPRINT_KEY_LENGTH} random characters, for example the output of `openssl rand -base64 32`."
                ),
            ),
            Some(key) if key.encode_utf16().count() < MIN_FINGERPRINT_KEY_LENGTH => v.error(
                "fingerprint_key",
                format!(
                    "must be at least {MIN_FINGERPRINT_KEY_LENGTH} characters (it is the whole secret behind every redacted value); was {}. Generate one with, for example, `openssl rand -base64 32`.",
                    key.encode_utf16().count()
                ),
            ),
            Some(_) => {}
        }
        for (field, names) in [
            ("additional_safe_request_headers", &self.additional_safe_request_headers),
            (
                "additional_safe_response_headers",
                &self.additional_safe_response_headers,
            ),
            ("safe_request_headers", &self.safe_request_headers),
            ("safe_response_headers", &self.safe_response_headers),
        ] {
            for name in list(names) {
                match name {
                    None => v.error(field, "header names must not be null"),
                    Some(name) => v.http_token(field, name),
                }
            }
        }
        for name in list(&self.safe_query_parameters) {
            match name.as_deref() {
                None => v.error("safe_query_parameters", "query parameter names must not be null"),
                Some("") => v.error("safe_query_parameters", "query parameter names must not be empty"),
                Some(name) if has_percent_escape(name) => v.error(
                    "safe_query_parameters",
                    format!(
                        "'{name}' contains a percent-escape, but names are matched after decoding; write '{}' instead",
                        decode_for_advice(name)
                    ),
                ),
                Some(_) => {}
            }
        }
        if !list(&self.safe_request_headers).is_empty() && !list(&self.additional_safe_request_headers).is_empty() {
            v.error(
                "safe_request_headers",
                "must not be set together with additional_safe_request_headers: safe_request_headers replaces the whitelist entirely, so adding to it is ambiguous",
            );
        }
        if !list(&self.safe_response_headers).is_empty() && !list(&self.additional_safe_response_headers).is_empty() {
            v.error(
                "safe_response_headers",
                "must not be set together with additional_safe_response_headers: safe_response_headers replaces the whitelist entirely, so adding to it is ambiguous",
            );
        }
    }
}

fn highest_one_bit(value: i32) -> i32 {
    if value <= 0 {
        0
    } else {
        1 << (31 - value.leading_zeros())
    }
}

/// Java's `String.strip`.
fn java_strip(text: &str) -> &str {
    text.trim_matches(|c: char| {
        matches!(c, '\u{1C}'..='\u{1F}')
            || (c.is_whitespace() && !matches!(c, '\u{A0}' | '\u{2007}' | '\u{202F}' | '\u{85}'))
    })
}

/// Java's `String.trim`.
fn java_trim(text: &str) -> &str {
    text.trim_matches(|c| c <= ' ')
}

/// `%[0-9A-Fa-f]{2}` anywhere in `name`.
fn has_percent_escape(name: &str) -> bool {
    name.as_bytes()
        .windows(3)
        .any(|w| w[0] == b'%' && w[1].is_ascii_hexdigit() && w[2].is_ascii_hexdigit())
}

/// `name` decoded as Java's `URLDecoder` decodes it, with `+` kept, or `name` itself where
/// that refuses it (a `%` without two hex digits after it).
fn decode_for_advice(name: &str) -> String {
    let bytes = name.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' {
            let next = name[i..].find('%').map_or(name.len(), |n| i + n);
            out.push_str(&name[i..next]);
            i = next;
            continue;
        }
        let mut run = Vec::new();
        while i < bytes.len() && bytes[i] == b'%' {
            let hex = name.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok());
            match hex {
                Some(byte) if bytes[i + 1].is_ascii_hexdigit() && bytes[i + 2].is_ascii_hexdigit() => run.push(byte),
                _ => return name.to_owned(),
            }
            i += 3;
        }
        out.push_str(&String::from_utf8_lossy(&run));
    }
    out
}

/// Problems found while validating, each under the path of the section that found it.
#[derive(Default)]
pub struct Validation {
    prefix: String,
    problems: Vec<ConfigProblem>,
}

/// A section of a [`Validation`], adding to the same problems under a longer path.
pub struct Nested<'v> {
    prefix: String,
    problems: &'v mut Vec<ConfigProblem>,
}

impl Validation {
    fn nested(&mut self, segment: &str) -> Nested<'_> {
        Nested {
            prefix: if self.prefix.is_empty() {
                segment.to_owned()
            } else {
                format!("{}.{segment}", self.prefix)
            },
            problems: &mut self.problems,
        }
    }
}

impl Nested<'_> {
    fn nested(&mut self, segment: &str) -> Nested<'_> {
        Nested {
            prefix: format!("{}.{segment}", self.prefix),
            problems: self.problems,
        }
    }

    fn error(&mut self, field: &str, message: impl Into<String>) {
        self.problems
            .push(ConfigProblem::new(Some(format!("{}.{field}", self.prefix)), message));
    }

    fn require_positive(&mut self, field: &str, value: i32) {
        if value <= 0 {
            self.error(
                field,
                format!("'{field}' must be a positive integer value, got: {value}"),
            );
        }
    }

    fn require_positive_duration(&mut self, field: &str, value: Duration, max: Duration) {
        if value.is_zero() {
            self.error(
                field,
                format!("'{field}' must be a positive duration, got: {}", format_duration(value)),
            );
        } else if value > max {
            self.error(
                field,
                format!(
                    "'{field}' exceeds maximum allowed duration of {}, got: {}",
                    format_duration(max),
                    format_duration(value)
                ),
            );
        }
    }

    fn fits_int_millis(&mut self, field: &str, value: Duration) {
        if value > MAX_INT_MILLIS {
            let days = MAX_INT_MILLIS.as_secs() / 86_400;
            self.error(
                field,
                format!(
                    "'{field}' must not exceed {}ms (about {days} days), but was {}. It is passed on as an int number of milliseconds; use {days}d or less.",
                    MAX_INT_MILLIS.as_millis(),
                    format_duration(value)
                ),
            );
        }
    }

    fn not_blank(&mut self, field: &str, value: Option<&str>) {
        match value {
            None => self.error(field, format!("'{field}' is required")),
            Some(value) if is_blank(value) => self.error(field, format!("'{field}' cannot be blank")),
            Some(_) => {}
        }
    }

    /// An HTTP token (RFC 9110 §5.6.2), as Java's `ValidatorUtils.httpToken` checks it.
    fn http_token(&mut self, field: &str, value: &str) {
        if value.is_empty() {
            self.error(
                field,
                "must not be empty; an HTTP token requires at least one character, got ''",
            );
            return;
        }
        let mut index = 0;
        for c in value.chars() {
            let token = c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c);
            if !token {
                self.error(
                    field,
                    format!(
                        "character '{c}' at index {index} is not a valid HTTP token character; names may only contain letters, digits, and !#$%&'*+-.^_`|~, got '{value}'"
                    ),
                );
                return;
            }
            index += c.len_utf16();
        }
    }
}

/// Reads `server.yaml` at `file`, or the built-in defaults when `text` is `None` (no file), and
/// validates it: the settings, or every problem at its line.
pub fn load(file: &Path, text: Option<&str>, env: Environment) -> Result<ServerConfig, ConfigError> {
    let Some(text) = text else {
        let config = ServerConfig::default();
        let problems = config.validate(env);
        return if problems.is_empty() {
            Ok(config)
        } else {
            Err(ConfigError::new(problems))
        };
    };
    let mut document = parse(text).map_err(|p| ConfigError::new(vec![p]).in_file(file, |_| None))?;
    interpolate_document(&mut document, env).map_err(|e| {
        let source = Source::new(&document);
        e.in_file(file, |path| source.position(path))
    })?;
    let source = Source::new(&document);
    let config: ServerConfig = match &document.root {
        None | Some(crate::yaml::Node::Null) => ServerConfig::default(),
        Some(root) => bind(root).map_err(|e| e.in_file(file, |path| source.position(path)))?,
    };
    let problems = config.validate(env);
    if problems.is_empty() {
        Ok(config)
    } else {
        Err(ConfigError::new(problems).in_file(file, |path| source.position(path)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advice_decodes_as_url_decoder() {
        assert_eq!(decode_for_advice("a%20b"), "a b");
        assert_eq!(decode_for_advice("a+b%2Bc"), "a+b+c");
        assert_eq!(decode_for_advice("%C3%A6"), "æ");
        assert_eq!(decode_for_advice("%zz%20"), "%zz%20");
    }

    #[test]
    fn default_shard_count_follows_the_cpus() {
        let storage = Storage::default();
        assert_eq!(storage.shard_count(1), 2);
        assert_eq!(storage.shard_count(6), 4);
        assert_eq!(storage.shard_count(64), 16);
    }
}
