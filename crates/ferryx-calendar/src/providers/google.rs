//! Google Calendar API v3.
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{date_start, segment, utc_time};
use crate::http::{HttpClient, HttpRequest};
use crate::model::{CalendarError, CalendarEvent, EventDraft, ProviderKind, Result, TimeWindow};
use crate::oauth::TokenKeeper;
use crate::provider::CalendarProvider;
use crate::secrets::SecretStore;

pub const API: &str = "https://www.googleapis.com/calendar/v3";
const PRIMARY: &str = "primary";
const MAX_PAGES: usize = 20;

pub struct GoogleCalendar {
    connection_id: String,
    calendars: Vec<String>,
    keeper: TokenKeeper,
    http: Arc<dyn HttpClient>,
}

impl GoogleCalendar {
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
                kind: ProviderKind::Google,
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

    async fn list_calendar_events(
        &self,
        calendar: &str,
        window: &TimeWindow,
    ) -> Result<Vec<CalendarEvent>> {
        let mut out = Vec::new();
        let mut page_token: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let mut url = url::Url::parse(&format!("{API}/calendars/{}/events", segment(calendar)))
                .map_err(|error| CalendarError::Invalid(error.to_string()))?;
            {
                let mut query = url.query_pairs_mut();
                query
                    .append_pair("singleEvents", "true")
                    .append_pair("orderBy", "startTime")
                    .append_pair("maxResults", "250")
                    .append_pair("timeMin", &window.start.to_rfc3339())
                    .append_pair("timeMax", &window.end.to_rfc3339());
                if let Some(token) = &page_token {
                    query.append_pair("pageToken", token);
                }
            }
            let page: EventPage =
                serde_json::from_value(self.call("GET", url.into(), None).await?)?;
            out.extend(
                page.items
                    .iter()
                    .filter_map(|item| self.event_of(calendar, item)),
            );
            match page.next_page_token {
                Some(token) => page_token = Some(token),
                None => break,
            }
        }
        Ok(out)
    }

    fn calendars(&self) -> Vec<String> {
        if self.calendars.is_empty() {
            vec![PRIMARY.to_owned()]
        } else {
            self.calendars.clone()
        }
    }

    fn default_calendar(&self, draft: Option<&EventDraft>) -> String {
        draft
            .and_then(|draft| draft.calendar_id.clone())
            .or_else(|| self.calendars.first().cloned())
            .unwrap_or_else(|| PRIMARY.to_owned())
    }

    async fn call(&self, method: &str, url: String, body: Option<Value>) -> Result<Value> {
        let token = self.keeper.access_token().await?;
        let mut request = HttpRequest::new(method, url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json");
        if let Some(body) = body {
            request = request
                .header("Content-Type", "application/json")
                .body(serde_json::to_vec(&body)?);
        }
        let response = self.http.send(request).await?;
        if response.status == 401 {
            return Err(CalendarError::Auth(
                "Google refused the access token; connect again".into(),
            ));
        }
        let response = response.check()?;
        if response.body.is_empty() {
            return Ok(Value::Null);
        }
        response.json()
    }

    fn event_of(&self, calendar_id: &str, item: &GoogleEvent) -> Option<CalendarEvent> {
        if item.status.as_deref() == Some("cancelled") {
            return None;
        }
        let (start, all_day) = item.start.as_ref()?.resolve()?;
        let (end, _) = item
            .end
            .as_ref()
            .and_then(GoogleTime::resolve)
            .unwrap_or((start, all_day));
        Some(CalendarEvent {
            provider: ProviderKind::Google,
            connection_id: self.connection_id.clone(),
            calendar_id: calendar_id.to_owned(),
            event_id: item.id.clone(),
            title: item.summary.clone().unwrap_or_default(),
            start,
            end,
            all_day,
            location: item.location.clone().filter(|l| !l.is_empty()),
            busy: item.transparency.as_deref() != Some("transparent"),
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoogleTime {
    #[serde(default)]
    date_time: Option<String>,
    #[serde(default)]
    date: Option<String>,
}

impl GoogleTime {
    fn resolve(&self) -> Option<(chrono::DateTime<chrono::Utc>, bool)> {
        if let Some(at) = self.date_time.as_deref().and_then(utc_time) {
            return Some((at, false));
        }
        self.date
            .as_deref()
            .and_then(date_start)
            .map(|at| (at, true))
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoogleEvent {
    id: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    location: Option<String>,
    #[serde(default)]
    transparency: Option<String>,
    #[serde(default)]
    start: Option<GoogleTime>,
    #[serde(default)]
    end: Option<GoogleTime>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventPage {
    #[serde(default)]
    items: Vec<GoogleEvent>,
    #[serde(default)]
    next_page_token: Option<String>,
}

fn body_of(draft: &EventDraft) -> Value {
    let time = |at: chrono::DateTime<chrono::Utc>| {
        if draft.all_day {
            json!({"date": at.with_timezone(&draft.zone()).date_naive().to_string()})
        } else {
            json!({"dateTime": at.to_rfc3339(), "timeZone": draft.time_zone})
        }
    };
    let mut end = draft.end;
    if draft.all_day
        && end.with_timezone(&draft.zone()).date_naive()
            <= draft.start.with_timezone(&draft.zone()).date_naive()
    {
        end = draft.start + chrono::Duration::days(1);
    }
    let mut body = json!({
        "summary": draft.title.trim(),
        "start": time(draft.start),
        "end": time(end),
    });
    if let Some(location) = &draft.location {
        body["location"] = json!(location);
    }
    if let Some(description) = &draft.description {
        body["description"] = json!(description);
    }
    body
}

#[async_trait]
impl CalendarProvider for GoogleCalendar {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Google
    }

    fn connection_id(&self) -> &str {
        &self.connection_id
    }

    fn writable(&self) -> bool {
        true
    }

    async fn list_events(&self, window: &TimeWindow) -> Result<Vec<CalendarEvent>> {
        const MAX_CONCURRENT_CALENDARS: usize = 6;
        let calendars = self.calendars();
        let mut out = Vec::new();
        if calendars.len() <= 1 {
            for calendar in calendars {
                out.extend(self.list_calendar_events(&calendar, window).await?);
            }
        } else {
            let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CALENDARS));
            let mut join_set = tokio::task::JoinSet::new();
            for calendar in calendars {
                let handle = self.clone_handle();
                let window = window.clone();
                let permit_sem = Arc::clone(&semaphore);
                join_set.spawn(async move {
                    let _permit = permit_sem.acquire_owned().await;
                    handle.list_calendar_events(&calendar, &window).await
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
        let calendar = self.default_calendar(Some(draft));
        let url = format!("{API}/calendars/{}/events", segment(&calendar));
        let created: GoogleEvent =
            serde_json::from_value(self.call("POST", url, Some(body_of(draft))).await?)?;
        self.event_of(&calendar, &created)
            .ok_or_else(|| CalendarError::Parse("Google returned an event without times".into()))
    }

    async fn update_event(&self, event_id: &str, draft: &EventDraft) -> Result<CalendarEvent> {
        draft.validate()?;
        let calendar = self.default_calendar(Some(draft));
        let url = format!(
            "{API}/calendars/{}/events/{}",
            segment(&calendar),
            segment(event_id)
        );
        let updated: GoogleEvent =
            serde_json::from_value(self.call("PATCH", url, Some(body_of(draft))).await?)?;
        self.event_of(&calendar, &updated)
            .ok_or_else(|| CalendarError::Parse("Google returned an event without times".into()))
    }

    async fn delete_event(&self, event_id: &str) -> Result<()> {
        let calendar = self.default_calendar(None);
        let url = format!(
            "{API}/calendars/{}/events/{}",
            segment(&calendar),
            segment(event_id)
        );
        self.call("DELETE", url, None).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::FixtureHttp;
    use crate::oauth::{OAuthSecret, Tokens, GOOGLE_TOKEN_URL};
    use crate::secrets::{secret_account, MemorySecretStore};
    use chrono::{Duration, TimeZone, Utc};

    fn store(expired: bool) -> Arc<dyn SecretStore> {
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let secret = OAuthSecret {
            client_id: "cid".into(),
            client_secret: Some("sec".into()),
            tokens: Tokens {
                access_token: "ya29.old".into(),
                refresh_token: Some("1//r".into()),
                expires_at: if expired {
                    Utc::now() - Duration::hours(1)
                } else {
                    Utc::now() + Duration::hours(1)
                },
            },
        };
        secrets
            .store(
                &secret_account("google-1"),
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
    async fn lists_events_across_pages() {
        let http = Arc::new(
            FixtureHttp::new()
                .once(
                    "GET",
                    &format!("{API}/calendars/primary/events"),
                    200,
                    include_str!("../../tests/fixtures/google_events_page1.json"),
                )
                .on(
                    "GET",
                    &format!("{API}/calendars/primary/events"),
                    200,
                    include_str!("../../tests/fixtures/google_events_page2.json"),
                ),
        );
        let google = GoogleCalendar::new("google-1", Vec::new(), store(false), http.clone());
        let events = google.list_events(&day()).await.unwrap();
        let titles: Vec<&str> = events.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(titles, vec!["Holiday", "Design review", "Focus time"]);
        assert!(events[0].all_day && events[0].busy);
        assert_eq!(events[1].start.to_rfc3339(), "2026-12-10T01:00:00+00:00");
        assert_eq!(events[1].location.as_deref(), Some("Room 3"));
        assert!(!events[2].busy, "transparent is free");
        let requests = http.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].header_value("Authorization"),
            Some("Bearer ya29.old")
        );
        assert!(
            requests[0].url.contains("singleEvents=true")
                && requests[0].url.contains("timeMin=2026-12-10")
        );
        assert!(requests[1].url.contains("pageToken=p2"));
    }

    #[tokio::test]
    async fn refreshes_an_expired_token_before_listing() {
        let http = Arc::new(
            FixtureHttp::new()
                .on(
                    "POST",
                    GOOGLE_TOKEN_URL,
                    200,
                    r#"{"access_token":"ya29.new","expires_in":3600}"#,
                )
                .on("GET", API, 200, r#"{"items":[]}"#),
        );
        let secrets = store(true);
        let google = GoogleCalendar::new(
            "google-1",
            vec!["team@group.calendar.google.com".into()],
            secrets.clone(),
            http.clone(),
        );
        assert!(google.list_events(&day()).await.unwrap().is_empty());
        let requests = http.requests();
        assert_eq!(requests[0].method, "POST");
        assert!(requests[0].body_text().contains("grant_type=refresh_token"));
        assert_eq!(
            requests[1].header_value("Authorization"),
            Some("Bearer ya29.new")
        );
        assert!(requests[1]
            .url
            .contains("/calendars/team%40group.calendar.google.com/events"));
        let stored: OAuthSecret =
            serde_json::from_slice(&secrets.load(&secret_account("google-1")).unwrap().unwrap())
                .unwrap();
        assert_eq!(stored.tokens.access_token, "ya29.new");
    }

    #[tokio::test]
    async fn creates_an_event() {
        let http = Arc::new(FixtureHttp::new().on(
            "POST",
            &format!("{API}/calendars/primary/events"),
            200,
            include_str!("../../tests/fixtures/google_created.json"),
        ));
        let google = GoogleCalendar::new("google-1", Vec::new(), store(false), http.clone());
        let draft = EventDraft {
            calendar_id: None,
            title: "Lunch".into(),
            start: Utc.with_ymd_and_hms(2026, 12, 11, 3, 0, 0).unwrap(),
            end: Utc.with_ymd_and_hms(2026, 12, 11, 4, 0, 0).unwrap(),
            all_day: false,
            location: None,
            description: None,
            time_zone: "Asia/Seoul".into(),
        };
        let created = google.create_event(&draft).await.unwrap();
        assert_eq!(created.event_id, "created123");
        let body: Value = serde_json::from_str(&http.requests()[0].body_text()).unwrap();
        assert_eq!(body["summary"], "Lunch");
        assert_eq!(body["start"]["timeZone"], "Asia/Seoul");
    }

    #[tokio::test]
    async fn an_unauthorized_answer_is_an_auth_error() {
        let http = Arc::new(FixtureHttp::new().on("GET", API, 401, "{}"));
        let google = GoogleCalendar::new("google-1", Vec::new(), store(false), http);
        assert!(matches!(
            google.list_events(&day()).await,
            Err(CalendarError::Auth(_))
        ));
    }
}
