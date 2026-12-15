//! The one trait every calendar connector implements.
use async_trait::async_trait;

use crate::model::{
    busy_blocks, BusyBlock, CalendarEvent, EventDraft, ProviderKind, Result, TimeWindow,
};

/// A calendar source. Reads are free to make; `create_event`, `update_event` and
/// `delete_event` are only ever called for an action the owner approved (the caller enforces
/// that, see [`crate::Registry::provider`]). A read-only source answers every write with
/// [`crate::CalendarError::ReadOnly`].
#[async_trait]
pub trait CalendarProvider: Send + Sync {
    fn kind(&self) -> ProviderKind;
    fn connection_id(&self) -> &str;
    /// False for a read-only source (an ICS subscription).
    fn writable(&self) -> bool;
    /// Every event overlapping `window`, recurring events expanded.
    async fn list_events(&self, window: &TimeWindow) -> Result<Vec<CalendarEvent>>;
    /// Busy time in `window`: the busy events, merged.
    async fn free_busy(&self, window: &TimeWindow) -> Result<Vec<BusyBlock>> {
        Ok(busy_blocks(&self.list_events(window).await?, window))
    }
    async fn create_event(&self, draft: &EventDraft) -> Result<CalendarEvent>;
    async fn update_event(&self, event_id: &str, draft: &EventDraft) -> Result<CalendarEvent>;
    async fn delete_event(&self, event_id: &str) -> Result<()>;
}
