//! Every account of the macOS Calendar app through EventKit.
//!
//! The EventKit code lives in `macos.rs` and is compiled only on macOS. Everywhere else
//! `other.rs` provides the same type, whose every call reports
//! [`crate::CalendarError::Unavailable`], so the other providers keep working.
use async_trait::async_trait;

use crate::model::{CalendarEvent, EventDraft, ProviderKind, Result, TimeWindow};
use crate::provider::CalendarProvider;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(not(target_os = "macos"))]
mod other;
#[cfg(not(target_os = "macos"))]
use other as platform;

/// The message every EventKit call answers off macOS.
pub const UNAVAILABLE: &str = "macOS Calendar (EventKit) is unavailable on this OS";

/// Whether EventKit can work on this OS at all.
pub const fn supported() -> bool {
    cfg!(target_os = "macos")
}

/// Asks for (or confirms) full calendar access. On macOS this shows the system prompt the first
/// time; a refusal is [`crate::CalendarError::Auth`] naming the setting to change.
pub async fn request_access() -> Result<()> {
    platform::request_access().await
}

pub struct EventKitCalendar {
    connection_id: String,
    calendars: Vec<String>,
}

impl EventKitCalendar {
    pub fn new(connection_id: &str, calendars: Vec<String>) -> Self {
        Self {
            connection_id: connection_id.to_owned(),
            calendars,
        }
    }
}

#[async_trait]
impl CalendarProvider for EventKitCalendar {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Eventkit
    }

    fn connection_id(&self) -> &str {
        &self.connection_id
    }

    fn writable(&self) -> bool {
        supported()
    }

    async fn list_events(&self, window: &TimeWindow) -> Result<Vec<CalendarEvent>> {
        platform::list_events(&self.connection_id, &self.calendars, window).await
    }

    async fn create_event(&self, draft: &EventDraft) -> Result<CalendarEvent> {
        draft.validate()?;
        platform::save_event(&self.connection_id, None, draft).await
    }

    async fn update_event(&self, event_id: &str, draft: &EventDraft) -> Result<CalendarEvent> {
        draft.validate()?;
        platform::save_event(&self.connection_id, Some(event_id), draft).await
    }

    async fn delete_event(&self, event_id: &str) -> Result<()> {
        platform::delete_event(event_id).await
    }
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::*;
    use crate::model::CalendarError;
    use chrono::{TimeZone, Utc};

    #[tokio::test]
    async fn every_call_is_unavailable_off_macos() {
        let calendar = EventKitCalendar::new("eventkit-1", Vec::new());
        assert!(!calendar.writable());
        let window = TimeWindow::new(
            Utc.with_ymd_and_hms(2026, 12, 10, 0, 0, 0).unwrap(),
            Utc.with_ymd_and_hms(2026, 12, 11, 0, 0, 0).unwrap(),
        );
        let unavailable = CalendarError::Unavailable(UNAVAILABLE.into());
        assert_eq!(
            calendar.list_events(&window).await,
            Err(unavailable.clone())
        );
        assert_eq!(calendar.delete_event("x").await, Err(unavailable.clone()));
        assert_eq!(request_access().await, Err(unavailable));
    }
}
