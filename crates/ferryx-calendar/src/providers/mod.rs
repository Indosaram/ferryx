//! One module per calendar service; each implements [`crate::CalendarProvider`].
pub mod caldav;
pub mod eventkit;
pub mod google;
pub mod ics;
pub mod microsoft;

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};

/// A path segment, percent-encoded.
pub(crate) fn segment(raw: &str) -> String {
    url::form_urlencoded::byte_serialize(raw.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

/// UTC midnight of an ISO date (`2026-12-10`).
pub(crate) fn date_start(raw: &str) -> Option<DateTime<Utc>> {
    NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|at| at.and_utc())
}

/// An RFC 3339 time, or a zone-less ISO time read as UTC (Graph with `outlook.timezone="UTC"`
/// sends `2026-12-10T01:00:00.0000000`).
pub(crate) fn utc_time(raw: &str) -> Option<DateTime<Utc>> {
    let raw = raw.trim();
    DateTime::parse_from_rfc3339(raw)
        .map(|at| at.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .map(|at| at.and_utc())
        })
}

/// Eight random lowercase hex digits.
pub(crate) fn random_hex() -> String {
    use rand::Rng;
    format!("{:08x}", rand::thread_rng().gen::<u32>())
}
