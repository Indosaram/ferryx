//! The provider-neutral calendar model: events, busy blocks, drafts and errors.
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

/// The calendar services Ferryx can connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    /// Google Calendar API v3 (OAuth, loopback + PKCE).
    Google,
    /// Microsoft 365 / Outlook over Microsoft Graph (OAuth device code).
    Microsoft,
    /// CalDAV: iCloud (app-specific password), Fastmail, Nextcloud and any other server.
    Caldav,
    /// A read-only ICS / webcal subscription URL.
    Ics,
    /// Every account of the macOS Calendar app through EventKit (macOS only).
    Eventkit,
}

impl ProviderKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Google => "google",
            Self::Microsoft => "microsoft",
            Self::Caldav => "caldav",
            Self::Ics => "ics",
            Self::Eventkit => "eventkit",
        }
    }

    /// The provider a word names, aliases included (`outlook`, `icloud`, `webcal`, `macos`...).
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "google" | "gcal" => Self::Google,
            "microsoft" | "outlook" | "m365" | "office365" => Self::Microsoft,
            "caldav" | "icloud" | "fastmail" | "nextcloud" => Self::Caldav,
            "ics" | "webcal" | "ical" => Self::Ics,
            "eventkit" | "macos" | "apple" => Self::Eventkit,
            _ => return None,
        })
    }
}

impl std::fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A half-open time window `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeWindow {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

impl TimeWindow {
    pub fn new(start: DateTime<Utc>, end: DateTime<Utc>) -> Self {
        Self { start, end }
    }

    /// Whether `[start, end)` overlaps the window. A zero-length event at `start` counts.
    pub fn overlaps(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> bool {
        start < self.end && (end > self.start || (end == start && start >= self.start))
    }
}

/// One event (one occurrence of a recurring event).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarEvent {
    pub provider: ProviderKind,
    pub connection_id: String,
    pub calendar_id: String,
    pub event_id: String,
    pub title: String,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub all_day: bool,
    pub location: Option<String>,
    /// False for an event marked free/transparent.
    pub busy: bool,
}

/// A busy stretch of time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BusyBlock {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

/// An event to create or update. Only ever written after the owner approved it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventDraft {
    /// The calendar to write to; `None` is the connection's default calendar.
    pub calendar_id: Option<String>,
    pub title: String,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub all_day: bool,
    pub location: Option<String>,
    pub description: Option<String>,
    /// IANA zone the event is shown in (`Asia/Seoul`).
    pub time_zone: String,
}

/// Longest title a draft may carry, in characters.
pub const MAX_TITLE_CHARS: usize = 300;
/// Longest span a draft may cover.
pub const MAX_DRAFT_DAYS: i64 = 14;

impl EventDraft {
    pub fn validate(&self) -> Result<(), CalendarError> {
        let title = self.title.trim();
        if title.is_empty() {
            return Err(CalendarError::Invalid("the event needs a title".into()));
        }
        if title.chars().count() > MAX_TITLE_CHARS {
            return Err(CalendarError::Invalid(format!(
                "the title is longer than {MAX_TITLE_CHARS} characters"
            )));
        }
        if self.end <= self.start {
            return Err(CalendarError::Invalid(
                "the event must end after it starts".into(),
            ));
        }
        if self.end - self.start > Duration::days(MAX_DRAFT_DAYS) {
            return Err(CalendarError::Invalid(format!(
                "the event may span at most {MAX_DRAFT_DAYS} days"
            )));
        }
        if self.time_zone.parse::<chrono_tz::Tz>().is_err() {
            return Err(CalendarError::Invalid(format!(
                "`{}` is not an IANA time zone",
                self.time_zone
            )));
        }
        Ok(())
    }

    /// The zone the draft names (validated drafts only; UTC otherwise).
    pub fn zone(&self) -> chrono_tz::Tz {
        self.time_zone.parse().unwrap_or(chrono_tz::UTC)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CalendarError {
    /// The provider cannot work here (EventKit off macOS, no OS keystore, no client id).
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// No such connection, or it has no stored credential.
    #[error("not connected: {0}")]
    NotConnected(String),
    /// Sign-in failed, was refused, or the token could not be refreshed.
    #[error("authorization failed: {0}")]
    Auth(String),
    #[error("HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("unreadable response: {0}")]
    Parse(String),
    /// A write to a read-only calendar (an ICS subscription).
    #[error("read-only: {0}")]
    ReadOnly(String),
    #[error("I/O: {0}")]
    Io(String),
    #[error("invalid: {0}")]
    Invalid(String),
}

impl From<std::io::Error> for CalendarError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

impl From<serde_json::Error> for CalendarError {
    fn from(error: serde_json::Error) -> Self {
        Self::Parse(error.to_string())
    }
}

pub type Result<T, E = CalendarError> = std::result::Result<T, E>;

/// Sorted, non-overlapping busy blocks; touching or overlapping blocks are joined.
pub fn merge_busy(mut blocks: Vec<BusyBlock>) -> Vec<BusyBlock> {
    blocks.retain(|block| block.end > block.start);
    blocks.sort_by_key(|block| (block.start, block.end));
    let mut merged: Vec<BusyBlock> = Vec::with_capacity(blocks.len());
    for block in blocks {
        match merged.last_mut() {
            Some(last) if block.start <= last.end => {
                if block.end > last.end {
                    last.end = block.end;
                }
            }
            _ => merged.push(block),
        }
    }
    merged
}

/// The busy time of `events` inside `window`: busy events clipped to it, merged.
pub fn busy_blocks(events: &[CalendarEvent], window: &TimeWindow) -> Vec<BusyBlock> {
    merge_busy(
        events
            .iter()
            .filter(|event| event.busy)
            .map(|event| BusyBlock {
                start: event.start.max(window.start),
                end: event.end.min(window.end),
            })
            .collect(),
    )
}

/// Error text an HTTP body may show the owner: trimmed to 300 bytes on a char boundary.
pub(crate) fn short_body(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    let mut end = text.len().min(300);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(h: u32, m: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 10, h, m, 0).unwrap()
    }

    fn draft() -> EventDraft {
        EventDraft {
            calendar_id: None,
            title: "Dentist".into(),
            start: at(9, 0),
            end: at(10, 0),
            all_day: false,
            location: None,
            description: None,
            time_zone: "Asia/Seoul".into(),
        }
    }

    #[test]
    fn a_valid_draft_passes() {
        assert_eq!(draft().validate(), Ok(()));
    }

    #[test]
    fn drafts_are_validated() {
        let mut empty = draft();
        empty.title = "  ".into();
        assert!(matches!(empty.validate(), Err(CalendarError::Invalid(_))));
        let mut long = draft();
        long.title = "x".repeat(MAX_TITLE_CHARS + 1);
        assert!(long.validate().is_err());
        let mut backwards = draft();
        backwards.end = backwards.start;
        assert!(backwards.validate().is_err());
        let mut wide = draft();
        wide.end = wide.start + Duration::days(15);
        assert!(wide.validate().is_err());
        let mut zone = draft();
        zone.time_zone = "Mars/Olympus".into();
        assert!(zone.validate().is_err());
    }

    #[test]
    fn provider_aliases_parse() {
        assert_eq!(
            ProviderKind::parse("Outlook"),
            Some(ProviderKind::Microsoft)
        );
        assert_eq!(ProviderKind::parse("icloud"), Some(ProviderKind::Caldav));
        assert_eq!(ProviderKind::parse("webcal"), Some(ProviderKind::Ics));
        assert_eq!(ProviderKind::parse("macos"), Some(ProviderKind::Eventkit));
        assert_eq!(ProviderKind::parse("yahoo"), None);
        for kind in [
            ProviderKind::Google,
            ProviderKind::Microsoft,
            ProviderKind::Caldav,
            ProviderKind::Ics,
            ProviderKind::Eventkit,
        ] {
            assert_eq!(ProviderKind::parse(kind.as_str()), Some(kind));
        }
    }

    #[test]
    fn busy_blocks_merge() {
        let merged = merge_busy(vec![
            BusyBlock {
                start: at(11, 0),
                end: at(12, 0),
            },
            BusyBlock {
                start: at(9, 0),
                end: at(10, 0),
            },
            BusyBlock {
                start: at(9, 30),
                end: at(10, 30),
            },
            BusyBlock {
                start: at(10, 30),
                end: at(10, 45),
            },
            BusyBlock {
                start: at(13, 0),
                end: at(13, 0),
            },
        ]);
        assert_eq!(
            merged,
            vec![
                BusyBlock {
                    start: at(9, 0),
                    end: at(10, 45)
                },
                BusyBlock {
                    start: at(11, 0),
                    end: at(12, 0)
                },
            ]
        );
    }
}
