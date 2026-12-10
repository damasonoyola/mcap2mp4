//! Times are nanoseconds since 1970 UTC, as recorded in the MCAP.

use anyhow::{bail, Context, Result};
use chrono::{DateTime, NaiveDateTime};

fn utc(ns: u64) -> DateTime<chrono::Utc> {
    DateTime::from_timestamp((ns / 1_000_000_000) as i64, (ns % 1_000_000_000) as u32)
        .unwrap_or_default()
}

/// `2026-01-02 03:04:05`, for the manifest and messages.
pub fn display(ns: u64) -> String {
    utc(ns).format("%Y-%m-%d %H:%M:%S").to_string()
}

/// `2026-01-02T03:04:05.123456Z`, the form MP4 metadata takes.
pub fn iso(ns: u64) -> String {
    utc(ns).format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

/// `2026-01-02T03:04:05.123456789Z`, to the nanosecond.
pub fn exact(ns: u64) -> String {
    utc(ns).format("%Y-%m-%dT%H:%M:%S%.9fZ").to_string()
}

/// Reads what [`exact`] writes.
pub fn parse_exact(text: &str) -> Option<u64> {
    let time = DateTime::parse_from_rfc3339(text.trim()).ok()?;
    u64::try_from(time.timestamp_nanos_opt()?).ok()
}

/// `2026-01-02T03-04-05Z`, for file names.
pub fn for_file_name(ns: u64) -> String {
    utc(ns).format("%Y-%m-%dT%H-%M-%SZ").to_string()
}

/// Reads a time typed by a person. Without an offset it is taken as UTC.
pub fn parse(text: &str) -> Result<u64> {
    let text = text.trim();
    let seconds = if let Ok(t) = DateTime::parse_from_rfc3339(text) {
        t.timestamp()
    } else {
        let formats = [
            "%Y-%m-%d %H:%M:%S",
            "%Y-%m-%dT%H:%M:%S",
            "%Y-%m-%d %H:%M",
            "%Y-%m-%dT%H:%M",
        ];
        match formats
            .iter()
            .find_map(|f| NaiveDateTime::parse_from_str(text, f).ok())
        {
            Some(t) => t.and_utc().timestamp(),
            None => bail!("cannot read the time {text:?}; write it like 2026-01-02 03:04:05 (UTC)"),
        }
    };
    if seconds < 0 {
        bail!("the time {text:?} is before 1970");
    }
    // Recorded times are 64-bit nanoseconds, which end in the year 2554.
    u64::try_from(seconds)
        .ok()
        .and_then(|seconds| seconds.checked_mul(1_000_000_000))
        .with_context(|| format!("the time {text:?} is too far in the future"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_utc() {
        let ns = 1_767_323_045_546_532_999;
        assert_eq!(display(ns), "2026-01-02 03:04:05");
        assert_eq!(for_file_name(ns), "2026-01-02T03-04-05Z");
    }

    #[test]
    fn parses_the_forms_people_type() {
        let expected = 1_767_323_045_000_000_000;
        for text in [
            "2026-01-02 03:04:05",
            "2026-01-02T03:04:05",
            "2026-01-02T03:04:05Z",
            "2026-01-01T22:04:05-05:00",
        ] {
            assert_eq!(parse(text).unwrap(), expected, "{text}");
        }
        assert_eq!(parse("2026-01-02 03:04").unwrap(), expected - 5_000_000_000);
    }

    #[test]
    fn rejects_what_is_not_a_time() {
        assert!(parse("yesterday").is_err());
    }

    #[test]
    fn rejects_times_the_recordings_cannot_hold() {
        assert!(parse("1969-12-31 23:59:59").is_err());
        assert!(parse("2554-01-01 00:00:00").is_ok());
        assert!(parse("2555-01-01 00:00:00").is_err());
        assert!(parse("9999-12-31 23:59:59").is_err());
    }

    #[test]
    fn exact_times_survive_writing_and_reading() {
        let ns = 1_787_543_192_524_104_617;
        assert_eq!(exact(ns), "2026-08-24T03:46:32.524104617Z");
        assert_eq!(parse_exact(&exact(ns)), Some(ns));
        assert_eq!(parse_exact("not a time"), None);
    }
}
