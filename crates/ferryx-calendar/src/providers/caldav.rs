//! CalDAV (RFC 4791): iCloud with an app-specific password, Fastmail, Nextcloud and others.
//!
//! The password lives in the secret store. With no calendars named on the connection, the
//! calendars are discovered: `current-user-principal` of the base URL, its
//! `calendar-home-set`, then every collection there that is a calendar holding events. Events
//! come from a `calendar-query` REPORT with a time range. An event's id is its resource URL;
//! an occurrence of a recurring event is `<url>#<start>`, and only a whole resource can be
//! changed or deleted.
use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine as _;

use super::random_hex;
use crate::http::{HttpClient, HttpRequest, HttpResponse};
use crate::ics_parse::{parse_events, render_event};
use crate::model::{CalendarError, CalendarEvent, EventDraft, ProviderKind, Result, TimeWindow};
use crate::provider::CalendarProvider;
use crate::secrets::{secret_account, SecretStore};
use crate::xml;

pub const ICLOUD_URL: &str = "https://caldav.icloud.com/";
pub const FASTMAIL_URL: &str = "https://caldav.fastmail.com/dav/";

const PRINCIPAL_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:current-user-principal/></d:prop></d:propfind>"#;
const HOME_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><c:calendar-home-set/></d:prop></d:propfind>"#;
const CALENDARS_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:resourcetype/><d:displayname/><c:supported-calendar-component-set/></d:prop></d:propfind>"#;

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

const DISCOVERY_CACHE_TTL: Duration = Duration::from_secs(15 * 60);
type DiscoveryCacheKey = (String, String, String);
static DISCOVERY_CACHE: LazyLock<Mutex<HashMap<DiscoveryCacheKey, (Instant, Vec<String>)>>> =
    LazyLock::new(Default::default);

pub struct CaldavCalendar {
    connection_id: String,
    base: String,
    username: String,
    calendars: Vec<String>,
    secrets: Arc<dyn SecretStore>,
    http: Arc<dyn HttpClient>,
}

impl CaldavCalendar {
    pub fn new(
        connection_id: &str,
        base: &str,
        username: &str,
        calendars: Vec<String>,
        secrets: Arc<dyn SecretStore>,
        http: Arc<dyn HttpClient>,
    ) -> Self {
        Self {
            connection_id: connection_id.to_owned(),
            base: base.to_owned(),
            username: username.to_owned(),
            calendars,
            secrets,
            http,
        }
    }

    fn authorization(&self) -> Result<String> {
        let password = self
            .secrets
            .load(&secret_account(&self.connection_id))?
            .ok_or_else(|| {
                CalendarError::NotConnected(format!(
                    "{} has no stored password",
                    self.connection_id
                ))
            })?;
        let mut raw = format!("{}:", self.username).into_bytes();
        raw.extend_from_slice(&password);
        Ok(format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(raw)
        ))
    }

    async fn send(
        &self,
        method: &str,
        url: &str,
        depth: Option<&str>,
        body: Option<(&str, Vec<u8>)>,
    ) -> Result<HttpResponse> {
        let mut request =
            HttpRequest::new(method, url).header("Authorization", self.authorization()?);
        if let Some(depth) = depth {
            request = request.header("Depth", depth);
        }
        if let Some((content_type, body)) = body {
            request = request.header("Content-Type", content_type).body(body);
        }
        let response = self.http.send(request).await?;
        if response.status == 401 || response.status == 403 {
            return Err(CalendarError::Auth(format!(
                "the CalDAV server refused the sign-in (HTTP {}); check the user name and app-specific password",
                response.status
            )));
        }
        response.check()
    }

    async fn propfind(&self, url: &str, depth: &str, body: &str) -> Result<xml::Node> {
        let response = self
            .send(
                "PROPFIND",
                url,
                Some(depth),
                Some(("application/xml; charset=utf-8", body.as_bytes().to_vec())),
            )
            .await?;
        xml::parse(&response.text())
    }

    fn join(&self, base: &str, href: &str) -> Result<String> {
        url::Url::parse(base)
            .and_then(|base| base.join(href.trim()))
            .map(String::from)
            .map_err(|error| CalendarError::Invalid(format!("bad CalDAV URL: {error}")))
    }

    fn discovery_cache_key(&self) -> DiscoveryCacheKey {
        (
            self.connection_id.clone(),
            self.base.clone(),
            self.username.clone(),
        )
    }

    pub(crate) fn invalidate_discovery_cache(&self) {
        let key = self.discovery_cache_key();
        DISCOVERY_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
    }

    async fn list_collection_events(
        &self,
        collection: &str,
        body: &str,
        window: &TimeWindow,
    ) -> Result<Vec<CalendarEvent>> {
        let response = match self
            .send(
                "REPORT",
                collection,
                Some("1"),
                Some(("application/xml; charset=utf-8", body.as_bytes().to_vec())),
            )
            .await
        {
            Ok(resp) => resp,
            Err(
                err @ CalendarError::Http {
                    status: 404 | 410, ..
                },
            ) => {
                self.invalidate_discovery_cache();
                return Err(err);
            }
            Err(err) => return Err(err),
        };
        let tree = xml::parse(&response.text())?;
        let mut out = Vec::new();
        for item in tree.all("response") {
            let (Some(href), Some(data)) = (item.text_of("href"), item.text_of("calendar-data"))
            else {
                continue;
            };
            let href = self.join(collection, &href)?;
            for mut event in parse_events(
                &data,
                window,
                ProviderKind::Caldav,
                &self.connection_id,
                collection,
            )? {
                event.event_id = match event
                    .event_id
                    .rsplit_once('@')
                    .filter(|(_, at)| chrono::DateTime::parse_from_rfc3339(at).is_ok())
                {
                    Some((_, at)) => format!("{href}#{at}"),
                    None => href.clone(),
                };
                out.push(event);
            }
        }
        Ok(out)
    }

    fn clone_handle(&self) -> Self {
        Self {
            connection_id: self.connection_id.clone(),
            base: self.base.clone(),
            username: self.username.clone(),
            calendars: self.calendars.clone(),
            secrets: self.secrets.clone(),
            http: self.http.clone(),
        }
    }

    /// The calendar collections to read: the connection's own, or the discovered ones.
    /// Discovery results are cached in-memory for 15 minutes and invalidated on HTTP 404/410.
    pub async fn collections(&self) -> Result<Vec<String>> {
        if !self.calendars.is_empty() {
            return Ok(self.calendars.clone());
        }
        let cache_key = self.discovery_cache_key();
        if let Some((cached_at, cached)) = DISCOVERY_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&cache_key)
            .cloned()
        {
            if cached_at.elapsed() < DISCOVERY_CACHE_TTL {
                return Ok(cached);
            }
        }
        let principal = self.propfind(&self.base, "0", PRINCIPAL_BODY).await?;
        let principal = principal
            .find("current-user-principal")
            .and_then(|node| node.text_of("href"))
            .ok_or_else(|| {
                CalendarError::Parse("the server named no current-user-principal".into())
            })?;
        let principal = self.join(&self.base, &principal)?;
        let home = self.propfind(&principal, "0", HOME_BODY).await?;
        let home = home
            .find("calendar-home-set")
            .and_then(|node| node.text_of("href"))
            .ok_or_else(|| CalendarError::Parse("the server named no calendar-home-set".into()))?;
        let home = self.join(&principal, &home)?;
        let listing = self.propfind(&home, "1", CALENDARS_BODY).await?;
        let mut found = Vec::new();
        for response in listing.all("response") {
            let Some(href) = response.text_of("href") else {
                continue;
            };
            let is_calendar = response
                .find("resourcetype")
                .is_some_and(|kinds| kinds.find("calendar").is_some());
            let components = response.find("supported-calendar-component-set");
            // A collection that lists its components must list VEVENT; one that lists none
            // takes every component.
            let holds_events = components.is_none_or(|set| {
                let comps = set.all("comp");
                comps.is_empty()
                    || comps.iter().any(|comp| {
                        comp.name_attr
                            .as_deref()
                            .is_some_and(|name| name.eq_ignore_ascii_case("VEVENT"))
                    })
            });
            if is_calendar && holds_events {
                found.push(self.join(&home, &href)?);
            }
        }
        DISCOVERY_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(cache_key, (Instant::now(), found.clone()));
        Ok(found)
    }

    fn occurrence_href(event_id: &str) -> Result<&str> {
        if event_id.contains('#') {
            return Err(CalendarError::Invalid(
                "one occurrence of a recurring CalDAV event cannot be changed on its own".into(),
            ));
        }
        Ok(event_id)
    }
}

#[async_trait]
impl CalendarProvider for CaldavCalendar {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Caldav
    }

    fn connection_id(&self) -> &str {
        &self.connection_id
    }

    fn writable(&self) -> bool {
        true
    }

    async fn list_events(&self, window: &TimeWindow) -> Result<Vec<CalendarEvent>> {
        const MAX_CONCURRENT_COLLECTIONS: usize = 6;
        let body = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
<d:prop><d:getetag/><c:calendar-data/></d:prop>
<c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT">
<c:time-range start="{}" end="{}"/>
</c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#,
            window.start.format("%Y%m%dT%H%M%SZ"),
            window.end.format("%Y%m%dT%H%M%SZ")
        );
        let collections = self.collections().await?;
        let mut out = Vec::new();
        if collections.len() <= 1 {
            for collection in collections {
                out.extend(
                    self.list_collection_events(&collection, &body, window)
                        .await?,
                );
            }
        } else {
            let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_COLLECTIONS));
            let mut join_set = tokio::task::JoinSet::new();
            for collection in collections {
                let handle = self.clone_handle();
                let body = body.clone();
                let window = window.clone();
                let permit_sem = Arc::clone(&semaphore);
                join_set.spawn(async move {
                    let _permit = permit_sem.acquire_owned().await;
                    handle
                        .list_collection_events(&collection, &body, &window)
                        .await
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
        let collection = match &draft.calendar_id {
            Some(id) => id.clone(),
            None => self
                .collections()
                .await?
                .into_iter()
                .next()
                .ok_or_else(|| {
                    CalendarError::NotConnected("the CalDAV account has no calendar".into())
                })?,
        };
        let uid = format!("ferryx-{}{}", random_hex(), random_hex());
        let base = if collection.ends_with('/') {
            collection.clone()
        } else {
            format!("{collection}/")
        };
        let href = self.join(&base, &format!("{uid}.ics"))?;
        let request = HttpRequest::new("PUT", &href)
            .header("Authorization", self.authorization()?)
            .header("Content-Type", "text/calendar; charset=utf-8")
            .header("If-None-Match", "*")
            .body(render_event(&uid, draft).into_bytes());
        self.http.send(request).await?.check()?;
        Ok(CalendarEvent {
            provider: ProviderKind::Caldav,
            connection_id: self.connection_id.clone(),
            calendar_id: collection,
            event_id: href,
            title: draft.title.trim().to_owned(),
            start: draft.start,
            end: draft.end,
            all_day: draft.all_day,
            location: draft.location.clone(),
            busy: true,
        })
    }

    async fn update_event(&self, event_id: &str, draft: &EventDraft) -> Result<CalendarEvent> {
        draft.validate()?;
        let href = Self::occurrence_href(event_id)?;
        let uid = href
            .rsplit('/')
            .next()
            .and_then(|name| name.strip_suffix(".ics"))
            .filter(|name| !name.is_empty())
            .unwrap_or("ferryx-event")
            .to_owned();
        self.send(
            "PUT",
            href,
            None,
            Some((
                "text/calendar; charset=utf-8",
                render_event(&uid, draft).into_bytes(),
            )),
        )
        .await?;
        let calendar_id = href
            .rsplit_once('/')
            .map(|(dir, _)| format!("{dir}/"))
            .unwrap_or_default();
        Ok(CalendarEvent {
            provider: ProviderKind::Caldav,
            connection_id: self.connection_id.clone(),
            calendar_id,
            event_id: href.to_owned(),
            title: draft.title.trim().to_owned(),
            start: draft.start,
            end: draft.end,
            all_day: draft.all_day,
            location: draft.location.clone(),
            busy: true,
        })
    }

    async fn delete_event(&self, event_id: &str) -> Result<()> {
        let href = Self::occurrence_href(event_id)?;
        self.send("DELETE", href, None, None).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::FixtureHttp;
    use crate::secrets::MemorySecretStore;
    use chrono::{TimeZone, Utc};

    const BASE: &str = "https://caldav.example.com/";

    fn secrets() -> Arc<dyn SecretStore> {
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        secrets
            .store(&secret_account("caldav-1"), b"app-specific-pw")
            .unwrap();
        secrets
    }

    fn window() -> TimeWindow {
        TimeWindow::new(
            Utc.with_ymd_and_hms(2026, 12, 7, 0, 0, 0).unwrap(),
            Utc.with_ymd_and_hms(2026, 12, 14, 0, 0, 0).unwrap(),
        )
    }

    fn discovering() -> FixtureHttp {
        FixtureHttp::new()
            .once(
                "PROPFIND",
                BASE,
                207,
                include_str!("../../tests/fixtures/caldav_principal.xml"),
            )
            .once(
                "PROPFIND",
                "https://caldav.example.com/123/principal/",
                207,
                include_str!("../../tests/fixtures/caldav_home.xml"),
            )
            .once(
                "PROPFIND",
                "https://caldav.example.com/123/calendars/",
                207,
                include_str!("../../tests/fixtures/caldav_calendars.xml"),
            )
    }

    #[tokio::test]
    async fn discovers_event_calendars_and_reads_a_time_range() {
        let http = Arc::new(discovering().on(
            "REPORT",
            "https://caldav.example.com/123/calendars/work/",
            207,
            include_str!("../../tests/fixtures/caldav_report.xml"),
        ));
        let caldav = CaldavCalendar::new(
            "caldav-1",
            BASE,
            "owner@icloud.com",
            Vec::new(),
            secrets(),
            http.clone(),
        );
        let events = caldav.list_events(&window()).await.unwrap();
        let summary: Vec<String> = events
            .iter()
            .map(|e| format!("{} {}", e.title, e.event_id))
            .collect();
        assert_eq!(
            summary,
            vec![
                "Gym https://caldav.example.com/123/calendars/work/gym.ics#2026-12-08T22:00:00+00:00",
                "Planning https://caldav.example.com/123/calendars/work/plan-1.ics",
                "Gym https://caldav.example.com/123/calendars/work/gym.ics#2026-12-10T22:00:00+00:00",
            ]
        );
        let requests = http.requests();
        let methods: Vec<&str> = requests.iter().map(|r| r.method.as_str()).collect();
        // The VTODO-only list, the scheduling inbox and the home itself are not read.
        assert_eq!(methods, vec!["PROPFIND", "PROPFIND", "PROPFIND", "REPORT"]);
        let report = &requests[3];
        assert_eq!(report.header_value("Depth"), Some("1"));
        assert!(report.body_text().contains(r#"start="20261207T000000Z""#));
        let expected = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("owner@icloud.com:app-specific-pw")
        );
        assert_eq!(
            report.header_value("Authorization"),
            Some(expected.as_str())
        );
    }

    #[tokio::test]
    async fn creates_with_a_put_that_never_overwrites() {
        let http = Arc::new(FixtureHttp::new().on(
            "PUT",
            "https://caldav.example.com/123/calendars/work/",
            201,
            "",
        ));
        let caldav =
            CaldavCalendar::new("caldav-1", BASE, "u", Vec::new(), secrets(), http.clone());
        let draft = EventDraft {
            calendar_id: Some("https://caldav.example.com/123/calendars/work/".into()),
            title: "Dinner".into(),
            start: Utc.with_ymd_and_hms(2026, 12, 11, 10, 0, 0).unwrap(),
            end: Utc.with_ymd_and_hms(2026, 12, 11, 12, 0, 0).unwrap(),
            all_day: false,
            location: None,
            description: None,
            time_zone: "Asia/Seoul".into(),
        };
        let created = caldav.create_event(&draft).await.unwrap();
        let put = &http.requests()[0];
        assert_eq!(put.header_value("If-None-Match"), Some("*"));
        assert_eq!(put.url, created.event_id);
        assert!(put.url.ends_with(".ics"));
        assert!(put.body_text().contains("SUMMARY:Dinner"));
    }

    #[tokio::test]
    async fn a_refused_sign_in_and_an_occurrence_delete_are_errors() {
        let http = Arc::new(FixtureHttp::new().on("PROPFIND", BASE, 401, ""));
        let caldav = CaldavCalendar::new("caldav-1", BASE, "u", Vec::new(), secrets(), http);
        assert!(matches!(
            caldav.list_events(&window()).await,
            Err(CalendarError::Auth(_))
        ));
        assert!(matches!(
            caldav
                .delete_event("https://caldav.example.com/a.ics#2026-12-08T22:00:00+00:00")
                .await,
            Err(CalendarError::Invalid(_))
        ));
        let missing = CaldavCalendar::new(
            "caldav-2",
            BASE,
            "u",
            Vec::new(),
            secrets(),
            Arc::new(FixtureHttp::new()),
        );
        assert!(matches!(
            missing.list_events(&window()).await,
            Err(CalendarError::NotConnected(_))
        ));
    }

    #[tokio::test]
    async fn discovery_cache_reuses_collections_and_invalidates_on_404() {
        let http = Arc::new(
            discovering()
                .once(
                    "PROPFIND",
                    BASE,
                    207,
                    include_str!("../../tests/fixtures/caldav_principal.xml"),
                )
                .once(
                    "PROPFIND",
                    "https://caldav.example.com/123/principal/",
                    207,
                    include_str!("../../tests/fixtures/caldav_home.xml"),
                )
                .once(
                    "PROPFIND",
                    "https://caldav.example.com/123/calendars/",
                    207,
                    include_str!("../../tests/fixtures/caldav_calendars.xml"),
                )
                .on(
                    "REPORT",
                    "https://caldav.example.com/123/calendars/work/",
                    404,
                    "not found",
                ),
        );
        let store = secrets();
        store
            .store(&secret_account("caldav-cache-test"), b"app-specific-pw")
            .unwrap();
        let caldav = CaldavCalendar::new(
            "caldav-cache-test",
            BASE,
            "u",
            Vec::new(),
            store,
            http.clone(),
        );
        caldav.invalidate_discovery_cache();

        let first = caldav.collections().await.unwrap();
        let second = caldav.collections().await.unwrap();
        assert_eq!(first, second);
        let propfinds_before = http
            .requests()
            .iter()
            .filter(|r| r.method == "PROPFIND")
            .count();
        assert_eq!(propfinds_before, 3, "second collections() must hit cache");

        // HTTP 404 on REPORT invalidates the cached discovery entry.
        let err = caldav.list_events(&window()).await;
        assert!(matches!(err, Err(CalendarError::Http { status: 404, .. })));

        let _ = caldav.collections().await.unwrap();
        let propfinds_after = http
            .requests()
            .iter()
            .filter(|r| r.method == "PROPFIND")
            .count();
        assert_eq!(
            propfinds_after, 6,
            "404 on REPORT must invalidate discovery cache"
        );
        caldav.invalidate_discovery_cache();
    }
}
