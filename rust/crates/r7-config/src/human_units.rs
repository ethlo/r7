//! Durations and sizes as a config file writes them: `10ms`, `5s`, `2m`, `1h`, `3d`; `1024`,
//! `8kb`, `200mb`, `1gb`.

use std::time::Duration;

use crate::problem::ConfigError;

const NOT_A_DURATION: &str = "is not a duration; write it as 10ms, 5s, 2m, 1h or 3d";
const NOT_A_SIZE: &str = "is not a size; write it as 1024, 8kb, 200mb or 1gb";

/// The longest duration a config value can hold: what Java's `Duration` holds, whole seconds in
/// a signed 64-bit count. Longer is refused, as it is there.
const MAX_SECONDS: u64 = i64::MAX as u64;

/// Reads a duration: whole digits and a unit (`ms`, `s`, `m`, `h` or `d`, any case), with spaces
/// and control characters around it ignored.
pub fn parse_duration(text: &str) -> Result<Duration, ConfigError> {
    let invalid = || ConfigError::message(format!("'{text}' {NOT_A_DURATION}"));
    let trimmed = java_trim(text).to_ascii_lowercase();
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    let (amount, unit) = trimmed.split_at(digits);
    if amount.is_empty() {
        return Err(invalid());
    }
    let seconds_per_unit: u64 = match unit {
        "ms" => 0,
        "s" => 1,
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        _ => return Err(invalid()),
    };
    let too_long = || ConfigError::message(format!("'{text}' is too long a duration"));
    let amount: u64 = amount
        .parse()
        .ok()
        .filter(|n| *n <= i64::MAX as u64)
        .ok_or_else(too_long)?;
    if seconds_per_unit == 0 {
        return Ok(Duration::from_millis(amount));
    }
    amount
        .checked_mul(seconds_per_unit)
        .filter(|s| *s <= MAX_SECONDS)
        .map(Duration::from_secs)
        .ok_or_else(too_long)
}

/// Reads a size in bytes: whole digits and an optional unit (`b`, `kb`, `mb` or `gb`, any case,
/// powers of 1024), with spaces and control characters around it ignored.
pub fn parse_size(text: &str) -> Result<u64, ConfigError> {
    let trimmed = java_trim(text);
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    let (amount, unit) = trimmed.split_at(digits);
    if amount.is_empty() {
        return Err(ConfigError::message(format!("'{text}' {NOT_A_SIZE}")));
    }
    let factor: u64 = match unit.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "kb" => 1 << 10,
        "mb" => 1 << 20,
        "gb" => 1 << 30,
        _ => return Err(ConfigError::message(format!("'{text}' {NOT_A_SIZE}"))),
    };
    amount
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(factor))
        .filter(|bytes| *bytes <= i64::MAX as u64)
        .ok_or_else(|| ConfigError::message(format!("'{text}' is too large a size")))
}

/// A duration as a config file writes it, in the largest unit that holds it exactly: `30s`,
/// `1500ms`, `2m`; nanoseconds when it is not whole milliseconds.
pub fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let nanos = duration.subsec_nanos();
    if !nanos.is_multiple_of(1_000_000) {
        return format!("{}ns", duration.as_nanos());
    }
    if nanos != 0 {
        return format!("{}ms", duration.as_millis());
    }
    match seconds {
        0 => "0ms".to_owned(),
        s if s.is_multiple_of(86_400) => format!("{}d", s / 86_400),
        s if s.is_multiple_of(3_600) => format!("{}h", s / 3_600),
        s if s.is_multiple_of(60) => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// A size as a config file writes it, in the largest unit that holds it exactly: `8kb`, `2mb`,
/// `1500b`.
pub fn format_size(bytes: u64) -> String {
    match bytes {
        0 => "0b".to_owned(),
        b if b.is_multiple_of(1 << 30) => format!("{}gb", b >> 30),
        b if b.is_multiple_of(1 << 20) => format!("{}mb", b >> 20),
        b if b.is_multiple_of(1 << 10) => format!("{}kb", b >> 10),
        b => format!("{b}b"),
    }
}

/// What Java's `String.trim()` removes: every character up to U+0020 at either end, spaces and
/// control characters alike, and nothing else (not a no-break space, not U+2003).
pub(crate) fn java_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c <= ' ')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_in_the_largest_exact_unit() {
        assert_eq!(format_duration(Duration::from_secs(30)), "30s");
        assert_eq!(format_duration(Duration::from_millis(1500)), "1500ms");
        assert_eq!(format_duration(Duration::ZERO), "0ms");
        assert_eq!(format_duration(Duration::from_secs(2 * 86_400)), "2d");
        assert_eq!(
            format_duration(Duration::from_secs(9_223_372_036_854_776)),
            "9223372036854776s"
        );
        assert_eq!(format_size(8192), "8kb");
        assert_eq!(format_size(1500), "1500b");
    }

    #[test]
    fn refuses_what_java_cannot_hold() {
        assert!(parse_duration("9223372036854775808ms").is_err());
        assert!(parse_duration("106751991167301d").is_err());
        assert_eq!(
            parse_duration("106751991167300d").unwrap().as_secs(),
            106_751_991_167_300 * 86_400
        );
        assert!(parse_size("9223372036854775807kb").is_err());
    }

    #[test]
    fn trims_only_what_java_trims() {
        assert_eq!(parse_duration("\t5s\u{1}").unwrap(), Duration::from_secs(5));
        assert!(parse_duration("\u{a0}5s").is_err());
    }
}
