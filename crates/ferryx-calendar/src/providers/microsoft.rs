//! Microsoft 365 / Outlook over Microsoft Graph v1.0.
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{segment, utc_time};
use crate::http::{HttpClient, HttpRequest};
use crate::model::{CalendarError, CalendarEvent, EventDraft, ProviderKind, Result, TimeWindow};
use crate::oauth::TokenKeeper;
use crate::provider::CalendarProvider;
use crate::secrets::SecretStore;

pub const API: &str = "https://graph.microsoft.com/v1.0";
const MAX_PAGES: usize = 20;
/// The calendar id events of the default calendar are reported under.
const DEFAULT: &str = "default";

pub struct MicrosoftCalendar {
    connection_id: String,
    calendars: Vec<String>,
    keeper: TokenKeeper,
    http: Arc<dyn HttpClient>,
}

impl MicrosoftCalendar {
    pub fn new(
        connection_id: &str,
        calendars: Vec<String>,
        secrets: Arc<dyn SecretStore>,
        http: Arc<dyn HttpClient>,
    ) -> Self {
        Self {
            connection_id: connection_id.to_owned(),
            calendars,
            keeper: TokenKeeper {
                kind: ProviderKind::Microsoft,
                connection_id: connection_id.to_owned(),
                secrets,
                http: http.clone(),
            },
            http,
        }
    }

    fn clone_handle(&self) -> Self {
        Self {
            connection_id: self.connection_id.clone(),
            calendars: self.calendars.clone(),
            keeper: TokenKeeper {
                kind: self.keeper.kind,
                connection_id: self.keeper.connection_id.clone(),
                secrets: self.keeper.secrets.clone(),
                http: self.keeper.http.clone(),
            },
            http: self.http.clone(),
        }
    }

    async fn list_scope_events(
        &self,
        calendar: &str,
        base: &str,
        window: &TimeWindow,
    ) -> Result<Vec<CalendarEvent>> {
        let mut out = Vec::new();
        let mut url =
            url::Url::parse(base).map_err(|error| CalendarError::Invalid(error.to_string()))?;
        url.query_pairs_mut()
            .append_pair("startDateTime", &window.start.to_rfc3339())
            .append_pair("endDateTime", &window.end.to_rfc3339())
            .append_pair("$top", "200")
            .append_pair(
                "$select",
                "id,subject,start,end,isAllDay,isCancelled,showAs,location",
            );
        let mut next = Some(String::from(url));
        for _ in 0..MAX_PAGES {
            let Some(page_url) = next.take() else {
                break;
            };
            let page: GraphPage = serde_json::from_value(self.call("GET", page_url, None).await?)?;
            out.extend(
                page.value
                    .iter()
                    .filter_map(|item| self.event_of(calendar, item)),
            );
            next = page.next_link;
        }
        Ok(out)
    }

    async fn call(&self, method: &str, url: String, body: Option<Value>) -> Result<Value> {
        let token = self.keeper.access_token().await?;
        let mut request = HttpRequest::new(method, url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json")
            .header("Prefer", "outlook.timezone=\"UTC\"");
        if let Some(body) = body {
            request = request
                .header("Content-Type", "application/json")
                .body(serde_json::to_vec(&body)?);
        }
        let response = self.http.send(request).await?;
        if response.status == 401 {
            return Err(CalendarError::Auth(
                "Microsoft refused the access token; connect again".into(),
            ));
        }
        let response = response.check()?;
        if response.body.is_empty() {
            return Ok(Value::Null);
        }
        response.json()
    }

    fn event_of(&self, calendar_id: &str, item: &GraphEvent) -> Option<CalendarEvent> {
        if item.is_cancelled {
            return None;
        }
        let start = utc_time(&item.start.as_ref()?.date_time)?;
        let end = item
            .end
            .as_ref()
            .and_then(|end| utc_time(&end.date_time))
            .unwrap_or(start);
        Some(CalendarEvent {
            provider: ProviderKind::Microsoft,
            connection_id: self.connection_id.clone(),
            calendar_id: calendar_id.to_owned(),
            event_id: item.id.clone(),
            title: item.subject.clone().unwrap_or_default(),
            start,
            end,
            all_day: item.is_all_day,
            location: item
                .location
                .as_ref()
                .and_then(|location| location.display_name.clone())
                .filter(|name| !name.is_empty()),
            busy: !matches!(item.show_as.as_deref(), Some("free")),
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphTime {
    date_time: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphLocation {
    #[serde(default)]
    display_name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphEvent {
    id: String,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    start: Option<GraphTime>,
    #[serde(default)]
    end: Option<GraphTime>,
    #[serde(default)]
    is_all_day: bool,
    #[serde(default)]
    is_cancelled: bool,
    #[serde(default)]
    show_as: Option<String>,
    #[serde(default)]
    location: Option<GraphLocation>,
}

#[derive(Debug, Deserialize)]
struct GraphPage {
    #[serde(default)]
    value: Vec<GraphEvent>,
    #[serde(default, rename = "@odata.nextLink")]
    next_link: Option<String>,
}

fn body_of(draft: &EventDraft) -> Value {
    let zone = draft.zone();
    let (start, end) = if draft.all_day {
        let first = draft.start.with_timezone(&zone).date_naive();
        let mut last = draft.end.with_timezone(&zone).date_naive();
        if last <= first {
            last = first + chrono::Duration::days(1);
        }
        (
            json!({"dateTime": format!("{first}T00:00:00"), "timeZone": draft.time_zone}),
            json!({"dateTime": format!("{last}T00:00:00"), "timeZone": draft.time_zone}),
        )
    } else {
        (
            json!({"dateTime": draft.start.format("%Y-%m-%dT%H:%M:%S").to_string(), "timeZone": "UTC"}),
            json!({"dateTime": draft.end.format("%Y-%m-%dT%H:%M:%S").to_string(), "timeZone": "UTC"}),
        )
    };
    let mut body = json!({
        "subject": draft.title.trim(),
        "start": start,
        "end": end,
        "isAllDay": draft.all_day,
    });
    if let Some(location) = &draft.location {
        body["location"] = json!({"displayName": location});
    }
    if let Some(description) = &draft.description {
        body["body"] = json!({"contentType": "text", "content": description});
    }
    body
}

#[async_trait]
impl CalendarProvider for MicrosoftCalendar {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Microsoft
    }

    fn connection_id(&self) -> &str {
        &self.connection_id
    }

    fn writable(&self) -> bool {
        true
    }

    async fn list_events(&self, window: &TimeWindow) -> Result<Vec<CalendarEvent>> {
        const MAX_CONCURRENT_CALENDARS: usize = 6;
        let scopes: Vec<(String, String)> = if self.calendars.is_empty() {
            vec![(DEFAULT.to_owned(), format!("{API}/me/calendarView"))]
        } else {
            self.calendars
                .iter()
                .map(|id| {
                    (
                        id.clone(),
                        format!("{API}/me/calendars/{}/calendarView", segment(id)),
                    )
                })
                .collect()
        };
        let mut out = Vec::new();
        if scopes.len() <= 1 {
            for (calendar, base) in scopes {
                out.extend(self.list_scope_events(&calendar, &base, window).await?);
            }
        } else {
            let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CALENDARS));
            let mut join_set = tokio::task::JoinSet::new();
            for (calendar, base) in scopes {
                let handle = self.clone_handle();
                let window = window.clone();
                let permit_sem = Arc::clone(&semaphore);
                join_set.spawn(async move {
                    let _permit = permit_sem.acquire_owned().await;
                    handle.list_scope_events(&calendar, &base, &window).await
                });
            }
            while let Some(joined) = join_set.join_next().await {
                let events = joined.map_err(|error| {
                    CalendarError::Invalid(format!("calendar task failed: {error}"))
                })??;
                out.extend(events);
            }
        }
        out.sort_by_key(|event| event.start);
        Ok(out)
    }

    async fn create_event(&self, draft: &EventDraft) -> Result<CalendarEvent> {
        draft.validate()?;
        let (calendar, url) = match draft
            .calendar_id
            .as_deref()
            .or(self.calendars.first().map(String::as_str))
        {
            Some(id) => (
                id.to_owned(),
                format!("{API}/me/calendars/{}/events", segment(id)),
            ),
            None => (DEFAULT.to_owned(), format!("{API}/me/events")),
        };
        let created: GraphEvent =
            serde_json::from_value(self.call("POST", url, Some(body_of(draft))).await?)?;
        self.event_of(&calendar, &created)
            .ok_or_else(|| CalendarError::Parse("Graph returned an event without times".into()))
    }

    async fn update_event(&self, event_id: &str, draft: &EventDraft) -> Result<CalendarEvent> {
        draft.validate()?;
        let url = format!("{API}/me/events/{}", segment(event_id));
        let updated: GraphEvent =
            serde_json::from_value(self.call("PATCH", url, Some(body_of(draft))).await?)?;
        let calendar = draft
            .calendar_id
            .clone()
            .unwrap_or_else(|| DEFAULT.to_owned());
        self.event_of(&calendar, &updated)
            .ok_or_else(|| CalendarError::Parse("Graph returned an event without times".into()))
    }

    async fn delete_event(&self, event_id: &str) -> Result<()> {
        let url = format!("{API}/me/events/{}", segment(event_id));
        self.call("DELETE", url, None).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::FixtureHttp;
    use crate::oauth::{OAuthSecret, Tokens};
    use crate::secrets::{secret_account, MemorySecretStore};
    use chrono::{Duration, TimeZone, Utc};

    fn store() -> Arc<dyn SecretStore> {
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let secret = OAuthSecret {
            client_id: "ms-cid".into(),
            client_secret: None,
            tokens: Tokens {
                access_token: "eyJ.live".into(),
                refresh_token: Some("M.r".into()),
                expires_at: Utc::now() + Duration::hours(1),
            },
        };
        secrets
            .store(
                &secret_account("microsoft-1"),
                &serde_json::to_vec(&secret).unwrap(),
            )
            .unwrap();
        secrets
    }

    fn day() -> TimeWindow {
        TimeWindow::new(
            Utc.with_ymd_and_hms(2026, 12, 10, 0, 0, 0).unwrap(),
            Utc.with_ymd_and_hms(2026, 12, 11, 0, 0, 0).unwrap(),
        )
    }

    #[tokio::test]
    async fn reads_the_calendar_view_and_follows_next_links() {
        let http = Arc::new(
            FixtureHttp::new()
                .on(
                    "GET",
                    &format!("{API}/me/calendarView?"),
                    200,
                    include_str!("../../tests/fixtures/ms_calendar_view.json"),
                )
                .on(
                    "GET",
                    "https://graph.microsoft.com/v1.0/me/calendarView/next",
                    200,
                    r#"{"value":[]}"#,
                ),
        );
        let outlook = MicrosoftCalendar::new("microsoft-1", Vec::new(), store(), http.clone());
        let events = outlook.list_events(&day()).await.unwrap();
        let titles: Vec<&str> = events.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(titles, vec!["1:1 with Kim", "Lunch block"]);
        assert_eq!(events[0].start.to_rfc3339(), "2026-12-10T01:00:00+00:00");
        assert_eq!(events[0].location.as_deref(), Some("Teams"));
        assert!(!events[1].busy, "showAs free is not busy");
        let requests = http.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].header_value("Prefer"),
            Some("outlook.timezone=\"UTC\"")
        );
        assert_eq!(
            requests[0].header_value("Authorization"),
            Some("Bearer eyJ.live")
        );
    }

    #[tokio::test]
    async fn creates_and_deletes_an_event() {
        let http = Arc::new(
            FixtureHttp::new()
                .on("POST", &format!("{API}/me/events"), 201, r#"{"id":"AAMk1","subject":"Lunch","start":{"dateTime":"2026-12-11T03:00:00.0000000","timeZone":"UTC"},"end":{"dateTime":"2026-12-11T04:00:00.0000000","timeZone":"UTC"}}"#)
                .on("DELETE", &format!("{API}/me/events/AAMk1"), 204, ""),
        );
        let outlook = MicrosoftCalendar::new("microsoft-1", Vec::new(), store(), http.clone());
        let draft = EventDraft {
            calendar_id: None,
            title: "Lunch".into(),
            start: Utc.with_ymd_and_hms(2026, 12, 11, 3, 0, 0).unwrap(),
            end: Utc.with_ymd_and_hms(2026, 12, 11, 4, 0, 0).unwrap(),
            all_day: false,
            location: Some("Cafe".into()),
            description: None,
            time_zone: "Asia/Seoul".into(),
        };
        let created = outlook.create_event(&draft).await.unwrap();
        assert_eq!(created.event_id, "AAMk1");
        assert_eq!(created.start, draft.start);
        let body: Value = serde_json::from_str(&http.requests()[0].body_text()).unwrap();
        assert_eq!(body["start"]["dateTime"], "2026-12-11T03:00:00");
        assert_eq!(body["location"]["displayName"], "Cafe");
        outlook.delete_event("AAMk1").await.unwrap();
    }
}
