//! EventKit off macOS: every call is unavailable.
use crate::model::{CalendarError, CalendarEvent, EventDraft, Result, TimeWindow};

fn unavailable<T>() -> Result<T> {
    Err(CalendarError::Unavailable(super::UNAVAILABLE.into()))
}

pub(super) async fn request_access() -> Result<()> {
    unavailable()
}

pub(super) async fn list_events(
    _connection_id: &str,
    _calendars: &[String],
    _window: &TimeWindow,
) -> Result<Vec<CalendarEvent>> {
    unavailable()
}

pub(super) async fn save_event(
    _connection_id: &str,
    _event_id: Option<&str>,
    _draft: &EventDraft,
) -> Result<CalendarEvent> {
    unavailable()
}

pub(super) async fn delete_event(_event_id: &str) -> Result<()> {
    unavailable()
}
