//! `server.yaml`: the gateway's listeners, limits, upstream pool and journal storage, with Java's
//! defaults, validation and messages, and the effective configuration the management view shows.

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::bind::{ConfigDuration, DataSize};
use crate::cidr::CidrRange;
use crate::human_units::{format_duration, format_size};
use crate::problem::{ConfigError, ConfigProblem};
use crate::validation::{MAX_INT_MILLIS, Validation, is_blank, java_strip};

pub use crate::load::Environment;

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
    pub retention: Option<Retention>,
}

/// When the gateway deletes the journal's segments: never unless set. The Rust gateway's own:
/// beside the Java one this is the reaper's work, and these are the settings of its `reaper.yaml`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Retention {
    pub ttl: Option<ConfigDuration>,
    pub tailers: Option<Vec<Option<String>>>,
    pub min_age: Option<ConfigDuration>,
}

#[derive(Clone, Default, Deserialize)]
pub struct JournalSecurity {
    pub additional_safe_request_headers: Option<Vec<Option<String>>>,
    pub additional_safe_response_headers: Option<Vec<Option<String>>>,
    pub safe_request_headers: Option<Vec<Option<String>>>,
    pub safe_response_headers: Option<Vec<Option<String>>>,
    pub fingerprint_key: Option<String>,
    pub safe_query_parameters: Option<Vec<Option<String>>>,
    pub safe_query_parameters_case_sensitive: Option<bool>,
}

/// The key never shows, as in Java's `JournalSecurityConfig.toString()`: it protects every
/// fingerprinted value in the journal.
impl std::fmt::Debug for JournalSecurity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JournalSecurity")
            .field("additional_safe_request_headers", &self.additional_safe_request_headers)
            .field(
                "additional_safe_response_headers",
                &self.additional_safe_response_headers,
            )
            .field("safe_request_headers", &self.safe_request_headers)
            .field("safe_response_headers", &self.safe_response_headers)
            .field("fingerprint_key", &self.fingerprint_key.as_ref().map(|_| "******"))
            .field("safe_query_parameters", &self.safe_query_parameters)
            .field(
                "safe_query_parameters_case_sensitive",
                &self.safe_query_parameters_case_sensitive,
            )
            .finish()
    }
}

fn list(value: &Option<Vec<Option<String>>>) -> &[Option<String>] {
    value.as_deref().unwrap_or_default()
}

fn duration(value: Option<ConfigDuration>, default: Duration) -> Duration {
    value.map_or(default, |d| d.0)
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
        let mut problems = Vec::new();
        let mut v = Validation::new(&mut problems);
        self.server().validate(&mut v.nested("server"));
        self.management().validate(&mut v.nested("management"), env);
        if self.management().port() == self.server().port() {
            v.nested("management").field_error(
                "port",
                format!(
                    "must differ from server.port, but both are {}: the gateway and the management port each need their own, whatever host they bind to",
                    self.server().port()
                ),
            );
        }
        self.http().validate(&mut v.nested("http"));
        self.proxy().validate(&mut v.nested("proxy"));
        self.limits().validate(&mut v.nested("limits"));
        self.storage().validate(&mut v.nested("storage"), env);
        problems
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
        let retention = storage.retention();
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
                "retention": {
                    "ttl": retention.ttl().map(format_duration),
                    "tailers": retention.tailers().collect::<Vec<_>>(),
                    "min_age": format_duration(retention.min_age()),
                },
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

    fn validate(&self, v: &mut Validation<'_>) {
        listen_host(v, &self.host(), "");
        if !(1..=65535).contains(&self.port()) {
            v.field_error("port", "must be between 1 and 65535");
        }
        v.require_positive_int("max_connections", Some(i64::from(self.max_connections())));
        v.require_positive_duration("idle_timeout", Some(self.idle_timeout()), MAX_INT_MILLIS);
        v.require_positive_int("backlog", Some(i64::from(self.backlog())));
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

    fn validate(&self, v: &mut Validation<'_>, env: Environment) {
        let from = if self.host.is_none() {
            format!(" (from {MANAGEMENT_HOST_VARIABLE})")
        } else {
            String::new()
        };
        listen_host(v, &self.host(env), &from);
        if !(1..=65535).contains(&self.port()) {
            v.field_error("port", "must be between 1 and 65535");
        }
        v.require_positive_duration(
            "request_parse_timeout",
            Some(self.request_parse_timeout()),
            MAX_INT_MILLIS,
        );
        v.require_positive_duration("idle_timeout", Some(self.idle_timeout()), MAX_INT_MILLIS);
        v.require_positive_int("max_connections", Some(i64::from(self.max_connections())));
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

    fn validate(&self, v: &mut Validation<'_>) {
        v.fits_int_millis("request_parse_timeout", Some(self.request_parse_timeout()));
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

    fn validate(&self, v: &mut Validation<'_>) {
        if self.max_connections_per_target() < 1 {
            v.field_error("max_connections_per_target", "must be >= 1");
        }
        v.fits_int_millis("max_request_time", Some(self.max_request_time()));
        v.fits_int_millis("ttl", Some(self.ttl()));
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

    fn validate(&self, v: &mut Validation<'_>) {
        if self.max_header_size() < 1024 {
            v.field_error("max_header_size", "must be >= 1024 bytes");
        }
        if self.max_header_size() > MAX_REGEX_INPUT_LENGTH {
            v.field_error(
                "max_header_size",
                format!(
                    "must be <= {MAX_REGEX_INPUT_LENGTH} bytes, the longest input configured regular expressions are budgeted for"
                ),
            );
        }
        if self.max_entity_size() < 1024 {
            v.field_error("max_entity_size", "must be >= 1KB");
        }
        if self.max_header_count() < 1 {
            v.field_error("max_header_count", "must be >= 1");
        }
        for cidr in list(&self.trusted_proxies) {
            if let Err(message) = CidrRange::parse(cidr.as_deref().unwrap_or_default()) {
                v.field_error("trusted_proxies", message);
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

    pub fn retention(&self) -> Retention {
        self.retention.clone().unwrap_or_default()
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

    fn validate(&self, v: &mut Validation<'_>, env: Environment) {
        self.journal_security().validate(&mut v.nested("journal_security"), env);
        v.not_blank("work_dir", Some(&self.work_dir(env)));
        let compression = self.compression();
        if compression != COMPRESSION_ZSTD && compression != COMPRESSION_NONE {
            let written = self.compression.as_deref().unwrap_or("null");
            v.field_error(
                "compression",
                format!("must be '{COMPRESSION_ZSTD}' or '{COMPRESSION_NONE}', but was '{written}'"),
            );
        }
        let level = self.compression_level();
        if !(MIN_COMPRESSION_LEVEL..=MAX_COMPRESSION_LEVEL).contains(&level) {
            v.field_error(
                "compression_level",
                format!(
                    "must be from {MIN_COMPRESSION_LEVEL} to {MAX_COMPRESSION_LEVEL}, but was {level}. Level 1 is the default and the measured sweet spot; higher levels cost throughput for little gain."
                ),
            );
        }
        // Only an explicit count can be wrong: the default is a power of two from 2 to 16
        let shard_count = self.shard_count(2);
        if shard_count < 1 {
            v.field_error("shard_count", "must be >= 1");
        } else if shard_count & (shard_count - 1) != 0 {
            let highest = highest_one_bit(shard_count);
            let next = if highest >= 1 << 30 { highest } else { highest << 1 };
            v.field_error(
                "shard_count",
                format!(
                    "must be a power of two, but was {shard_count}. The nearest valid values are {highest} and {next}."
                ),
            );
        }
        let size = self.shard_size();
        if size < MIN_SEGMENT_SIZE {
            v.field_error(
                "shard_size",
                format!(
                    "must be at least {MIN_SEGMENT_SIZE} bytes, but was {size}. A segment has to hold the preamble plus at least one entry."
                ),
            );
        } else if size > MAX_SEGMENT_SIZE {
            v.field_error(
                "shard_size",
                format!("must not exceed {MAX_SEGMENT_SIZE} bytes, but was {size}. Readers address segment offsets with ints."),
            );
        } else if !size.is_multiple_of(SEGMENT_SIZE_MULTIPLE) {
            v.field_error(
                "shard_size",
                format!(
                    "must be a multiple of {SEGMENT_SIZE_MULTIPLE} bytes ({}KB), but was {size}. Journal segments are cut into blocks of that size.",
                    SEGMENT_SIZE_MULTIPLE / 1024
                ),
            );
        }
        self.retention().validate(&mut v.nested("retention"));
    }
}

impl Retention {
    /// How long a segment is kept at most, whether it was read or not. Unless set, one that was not
    /// read is kept.
    pub fn ttl(&self) -> Option<Duration> {
        self.ttl.map(|ttl| ttl.0)
    }

    /// The checkpoint directories of the tailers that must all be done with a segment before it is
    /// deleted.
    pub fn tailers(&self) -> impl Iterator<Item = &str> {
        names(&self.tailers)
    }

    /// How old a segment the tailers are done with must be before it is deleted.
    pub fn min_age(&self) -> Duration {
        duration(self.min_age, Duration::from_secs(60 * 60))
    }

    fn validate(&self, v: &mut Validation<'_>) {
        if self.ttl().is_some_and(|ttl| ttl.is_zero()) {
            v.field_error("ttl", "must be positive, was 0ms");
        }
        if list(&self.tailers).iter().any(|t| t.as_deref().is_none_or(is_blank)) {
            v.field_error("tailers", "must not contain a blank entry");
        }
    }
}

impl JournalSecurity {
    /// The request headers whose values are shown: Java's `resolveSafeRequestHeaders`.
    pub fn safe_request_headers(&self) -> crate::safe_headers::HeaderNameSet {
        crate::safe_headers::HeaderNameSet::resolve(
            crate::safe_headers::SAFE_REQUEST_HEADERS,
            names(&self.additional_safe_request_headers),
            names(&self.safe_request_headers),
        )
    }

    /// The response headers whose values are shown: Java's `resolveSafeResponseHeaders`.
    pub fn safe_response_headers(&self) -> crate::safe_headers::HeaderNameSet {
        crate::safe_headers::HeaderNameSet::resolve(
            crate::safe_headers::SAFE_RESPONSE_HEADERS,
            names(&self.additional_safe_response_headers),
            names(&self.safe_response_headers),
        )
    }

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

    fn validate(&self, v: &mut Validation<'_>, env: Environment) {
        match self.fingerprint_key(env) {
            None => v.field_error(
                "fingerprint_key",
                format!(
                    "is required: it keys the fingerprint r7 writes in place of every redacted header and query parameter value. Set it, or the {FINGERPRINT_KEY_VARIABLE} environment variable, to at least {MIN_FINGERPRINT_KEY_LENGTH} random characters, for example the output of `openssl rand -base64 32`."
                ),
            ),
            Some(key) if key.encode_utf16().count() < MIN_FINGERPRINT_KEY_LENGTH => v.field_error(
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
                    None => v.field_error(field, "header names must not be null"),
                    Some(name) => {
                        v.http_token(field, Some(name));
                    }
                }
            }
        }
        for name in list(&self.safe_query_parameters) {
            match name.as_deref() {
                None => v.field_error("safe_query_parameters", "query parameter names must not be null"),
                Some("") => v.field_error("safe_query_parameters", "query parameter names must not be empty"),
                Some(name) if has_percent_escape(name) => v.field_error(
                    "safe_query_parameters",
                    format!(
                        "'{name}' contains a percent-escape, but names are matched after decoding; {}",
                        match decode_for_advice(name) {
                            Some(decoded) => format!("write '{decoded}' instead"),
                            None => "its escapes are not UTF-8, so no name matches it".to_owned(),
                        }
                    ),
                ),
                Some(_) => {}
            }
        }
        if !list(&self.safe_request_headers).is_empty() && !list(&self.additional_safe_request_headers).is_empty() {
            v.field_error(
                "safe_request_headers",
                "must not be set together with additional_safe_request_headers: safe_request_headers replaces the whitelist entirely, so adding to it is ambiguous",
            );
        }
        if !list(&self.safe_response_headers).is_empty() && !list(&self.additional_safe_response_headers).is_empty() {
            v.field_error(
                "safe_response_headers",
                "must not be set together with additional_safe_response_headers: safe_response_headers replaces the whitelist entirely, so adding to it is ambiguous",
            );
        }
    }
}

/// Refuses a `host` that no address or name can be written as, which the start would only find out
/// when it listens. Whether a name resolves, or an address is this machine's, is not known here.
fn listen_host(v: &mut Validation<'_>, host: &str, from: &str) {
    let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    let (address, zone) = bare
        .split_once('%')
        .map_or((bare, None), |(address, zone)| (address, Some(zone)));
    let address = address.parse::<std::net::Ipv6Addr>().is_ok() && zone.is_none_or(is_interface);
    let named = !host.is_empty() && host.chars().all(|c| c.is_alphanumeric() || "-_.".contains(c));
    if !named && !address {
        v.field_error(
            "host",
            format!(
                "must be an IP address or a host name, without a scheme or port (0.0.0.0 is every IPv4 interface), got '{host}'{from}"
            ),
        );
    }
}

/// What Linux takes as an interface's name, or its number.
fn is_interface(zone: &str) -> bool {
    (1..=15).contains(&zone.len()) && !zone.contains(|c: char| c.is_whitespace() || c.is_control() || "/:%".contains(c))
}

fn highest_one_bit(value: i32) -> i32 {
    if value <= 0 {
        0
    } else {
        1 << (31 - value.leading_zeros())
    }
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

/// `name` decoded as Java's `decodeForAdvice` decodes it, with `+` kept, or `name` itself where
/// a `%` has no two ASCII hex digits after it. `None` where the escaped bytes are not UTF-8.
fn decode_for_advice(name: &str) -> Option<String> {
    let bytes = name.as_bytes();
    // Java's URLDecoder refuses the whole name for a malformed escape anywhere in it
    let malformed = bytes.iter().enumerate().any(|(i, &b)| {
        b == b'%'
            && !(bytes.get(i + 1).is_some_and(u8::is_ascii_hexdigit)
                && bytes.get(i + 2).is_some_and(u8::is_ascii_hexdigit))
    });
    if malformed {
        return Some(name.to_owned());
    }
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
                _ => return Some(name.to_owned()),
            }
            i += 3;
        }
        out.push_str(&String::from_utf8(run).ok()?);
    }
    Some(out)
}

/// Reads `server.yaml` at `file`, or the built-in defaults when `text` is `None` (no file), and
/// validates it: the settings, or every problem at its line.
pub fn load(file: &Path, text: Option<&str>, env: Environment) -> Result<ServerConfig, ConfigError> {
    crate::load::load(file, text, env, |config: &ServerConfig| config.validate(env))
}

fn names(list: &Option<Vec<Option<String>>>) -> impl Iterator<Item = &str> {
    list.iter().flatten().flatten().map(String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advice_decodes_as_url_decoder() {
        assert_eq!(decode_for_advice("a%20b").as_deref(), Some("a b"));
        assert_eq!(decode_for_advice("a+b%2Bc").as_deref(), Some("a+b+c"));
        assert_eq!(decode_for_advice("%C3%A6").as_deref(), Some("æ"));
        assert_eq!(decode_for_advice("%zz%20").as_deref(), Some("%zz%20"));
        assert_eq!(decode_for_advice("x%ED%A0%80"), None);
        assert_eq!(decode_for_advice("t%ED%A0%80a%zz").as_deref(), Some("t%ED%A0%80a%zz"));
    }

    #[test]
    fn the_fingerprint_key_never_shows_in_debug_output() {
        let key = "k".repeat(40);
        let config = ServerConfig {
            storage: Some(Storage {
                journal_security: Some(JournalSecurity {
                    fingerprint_key: Some(key.clone()),
                    ..JournalSecurity::default()
                }),
                ..Storage::default()
            }),
            ..ServerConfig::default()
        };
        let shown = format!("{config:?} {config:#?}");
        assert!(!shown.contains(&key), "{shown}");
        assert!(shown.contains("fingerprint_key: Some(\"******\")"), "{shown}");
    }

    #[test]
    fn retention_has_no_ttl_unless_set_and_refuses_what_it_cannot_use() {
        let read = |retention: &str| {
            let key = "k".repeat(40);
            let text = format!("storage:\n  journal_security:\n    fingerprint_key: {key}\n{retention}");
            load(Path::new("server.yaml"), Some(&text), &|_| None)
        };
        let shown = |retention: &str| {
            let config = read(retention).expect("valid");
            config.effective(&|_| None, 1)["storage"]["retention"].clone()
        };
        assert_eq!(shown(""), json!({"ttl": null, "tailers": [], "min_age": "1h"}));
        assert_eq!(
            shown("  retention:\n    ttl: 36h\n    tailers: [/checkpoints/tailer]\n    min_age: 0s\n"),
            json!({"ttl": "36h", "tailers": ["/checkpoints/tailer"], "min_age": "0ms"})
        );
        for (retention, line) in [
            (
                "ttl: 0s",
                "server.yaml:5:5: storage.retention.ttl: must be positive, was 0ms",
            ),
            (
                "tailers: [a, ' ']",
                "server.yaml:5:5: storage.retention.tailers: must not contain a blank entry",
            ),
            (
                "poll_interval: 1m",
                "server.yaml:5:5: storage.retention.poll_interval: unknown option 'poll_interval'; the options here are min_age, tailers, ttl",
            ),
        ] {
            let refused = read(&format!("  retention:\n    {retention}\n")).expect_err(retention);
            assert_eq!(refused.lines().first().map(String::as_str), Some(line));
        }
    }

    #[test]
    fn what_cannot_be_listened_on_is_refused() {
        let read = |text: &str, management_host: Option<&str>| {
            let env = |name: &str| match name {
                FINGERPRINT_KEY_VARIABLE => Some("k".repeat(40)),
                MANAGEMENT_HOST_VARIABLE => management_host.map(str::to_owned),
                _ => None,
            };
            load(Path::new("server.yaml"), Some(text), &env)
                .map(|_| ())
                .map_err(|e| e.lines().first().cloned().unwrap_or_default())
        };
        for host in [
            "127.0.0.1",
            "::",
            "[::1]",
            "fe80::1%eth0",
            "localhost",
            "r7_a.internal.",
        ] {
            assert_eq!(
                read(&format!("server: {{host: '{host}'}}"), Some(host)),
                Ok(()),
                "{host}"
            );
        }
        for host in [
            "",
            " ",
            "*",
            "0.0.0.0:80",
            "http://0.0.0.0",
            " 0.0.0.0",
            "[0.0.0.0]",
            "::1:80:x",
            "::1%",
            "::1%bad zone",
            "::1%a%b",
            "::1%longer-than-an-interface",
        ] {
            for section in ["server", "management"] {
                let refused = read(&format!("{section}: {{host: '{host}'}}"), None).expect_err(host);
                assert!(
                    refused.contains(&format!("{section}.host: must be an IP address")),
                    "{refused}"
                );
            }
        }
        let refused = read("", Some("0.0.0.0:9")).expect_err("a port");
        assert!(
            refused.ends_with("got '0.0.0.0:9' (from R7_MANAGEMENT_HOST)"),
            "{refused}"
        );
        let refused = read("server: {port: 18888}", None).expect_err("one port twice");
        assert!(
            refused.contains("management.port: must differ from server.port, but both are 18888"),
            "{refused}"
        );
        let refused = read("storage: {work_dir: ''}", None).expect_err("no directory");
        assert!(
            refused.contains("storage.work_dir: 'work_dir' cannot be blank"),
            "{refused}"
        );
    }

    #[test]
    fn default_shard_count_follows_the_cpus() {
        let storage = Storage::default();
        assert_eq!(storage.shard_count(1), 2);
        assert_eq!(storage.shard_count(6), 4);
        assert_eq!(storage.shard_count(64), 16);
    }
}
