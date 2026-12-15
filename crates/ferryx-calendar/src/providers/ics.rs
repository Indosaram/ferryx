//! A read-only ICS / webcal subscription.
use std::sync::Arc;

use async_trait::async_trait;

use crate::http::{HttpClient, HttpRequest};
use crate::ics_parse::parse_events;
use crate::model::{CalendarError, CalendarEvent, EventDraft, ProviderKind, Result, TimeWindow};
use crate::provider::CalendarProvider;

/// The `https`/`http` URL of a feed: `webcal://` and `webcals://` become `https://`; any other
/// scheme is refused.
pub fn feed_url(raw: &str) -> Result<String> {
    let raw = raw.trim();
    let strip = |scheme: &str| {
        raw.get(..scheme.len())
            .filter(|head| head.eq_ignore_ascii_case(scheme))
            .map(|_| &raw[scheme.len()..])
    };
    let mapped = match strip("webcals://").or_else(|| strip("webcal://")) {
        Some(rest) => format!("https://{rest}"),
        None => raw.to_owned(),
    };
    let url = url::Url::parse(&mapped)
        .map_err(|error| CalendarError::Invalid(format!("bad feed URL: {error}")))?;
    if !matches!(url.scheme(), "https" | "http") || url.host_str().is_none() {
        return Err(CalendarError::Invalid(
            "a feed URL must be http(s) or webcal".into(),
        ));
    }
    Ok(url.into())
}

pub struct IcsSubscription {
    connection_id: String,
    url: String,
    http: Arc<dyn HttpClient>,
}

impl IcsSubscription {
    pub fn new(connection_id: &str, url: &str, http: Arc<dyn HttpClient>) -> Result<Self> {
        Ok(Self {
            connection_id: connection_id.to_owned(),
            url: feed_url(url)?,
            http,
        })
    }

    fn read_only(&self) -> CalendarError {
        CalendarError::ReadOnly(format!(
            "{} is a read-only subscription",
            self.connection_id
        ))
    }
}

#[async_trait]
impl CalendarProvider for IcsSubscription {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Ics
    }

    fn connection_id(&self) -> &str {
        &self.connection_id
    }

    fn writable(&self) -> bool {
        false
    }

    async fn list_events(&self, window: &TimeWindow) -> Result<Vec<CalendarEvent>> {
        let response = self
            .http
            .send(HttpRequest::new("GET", &self.url).header("Accept", "text/calendar"))
            .await?
            .check()?;
        parse_events(
            &response.text(),
            window,
            ProviderKind::Ics,
            &self.connection_id,
            &self.url,
        )
    }

    async fn create_event(&self, _draft: &EventDraft) -> Result<CalendarEvent> {
        Err(self.read_only())
    }

    async fn update_event(&self, _event_id: &str, _draft: &EventDraft) -> Result<CalendarEvent> {
        Err(self.read_only())
    }

    async fn delete_event(&self, _event_id: &str) -> Result<()> {
        Err(self.read_only())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::FixtureHttp;
    use chrono::{TimeZone, Utc};

    #[test]
    fn webcal_maps_to_https_and_other_schemes_are_refused() {
        assert_eq!(
            feed_url("webcal://example.com/a.ics").unwrap(),
            "https://example.com/a.ics"
        );
        assert_eq!(
            feed_url("WEBCALS://Example.com/A.ics").unwrap(),
            "https://example.com/A.ics"
        );
        assert_eq!(feed_url("https://x.test/f").unwrap(), "https://x.test/f");
        assert!(feed_url("file:///etc/passwd").is_err());
        assert!(feed_url("not a url").is_err());
    }

    #[tokio::test]
    async fn reads_the_feed_and_refuses_writes() {
        let http = Arc::new(FixtureHttp::new().on(
            "GET",
            "https://example.com/team.ics",
            200,
            include_str!("../../tests/fixtures/feed.ics"),
        ));
        let feed =
            IcsSubscription::new("ics-1", "webcal://example.com/team.ics", http.clone()).unwrap();
        assert!(!feed.writable());
        let window = TimeWindow::new(
            Utc.with_ymd_and_hms(2026, 12, 10, 0, 0, 0).unwrap(),
            Utc.with_ymd_and_hms(2026, 12, 11, 0, 0, 0).unwrap(),
        );
        let events = feed.list_events(&window).await.unwrap();
        assert!(events
            .iter()
            .any(|e| e.event_id == "review-1" && e.provider == ProviderKind::Ics));
        assert_eq!(http.requests()[0].url, "https://example.com/team.ics");
        let busy = feed.free_busy(&window).await.unwrap();
        assert!(!busy.is_empty());
        assert!(matches!(
            feed.delete_event("review-1").await,
            Err(CalendarError::ReadOnly(_))
        ));
        let draft = EventDraft {
            calendar_id: None,
            title: "x".into(),
            start: window.start,
            end: window.end,
            all_day: false,
            location: None,
            description: None,
            time_zone: "UTC".into(),
        };
        assert!(matches!(
            feed.create_event(&draft).await,
            Err(CalendarError::ReadOnly(_))
        ));
    }
}
