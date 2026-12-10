//! The owner's calendar connections: non-secret metadata in one JSON file, every token or
//! password in the [`SecretStore`].
//!
//! [`Registry::open`], [`Registry::add`] and [`Registry::remove`] do synchronous file I/O; an
//! async caller runs them on a blocking thread. [`Registry::read`] only touches the network.
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::http::HttpClient;
use crate::model::{busy_blocks, BusyBlock, CalendarError, CalendarEvent, ProviderKind, Result, TimeWindow};
use crate::provider::CalendarProvider;
use crate::providers::{caldav::CaldavCalendar, eventkit::EventKitCalendar, google::GoogleCalendar};
use crate::providers::{ics::IcsSubscription, microsoft::MicrosoftCalendar};
use crate::secrets::{secret_account, SecretStore};

/// One connected calendar account or feed. Holds no secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    /// `<kind>-<n>`, unique in the registry (`google-1`).
    pub id: String,
    pub kind: ProviderKind,
    /// What the owner calls it (`Work iCloud`).
    pub label: String,
    /// The CalDAV base URL or the ICS feed URL.
    #[serde(default)]
    pub url: Option<String>,
    /// The CalDAV user name.
    #[serde(default)]
    pub username: Option<String>,
    /// Calendars to read; empty reads the account's default (Google, Microsoft), every
    /// discovered event calendar (CalDAV) or every calendar (EventKit).
    #[serde(default)]
    pub calendars: Vec<String>,
    pub created_at: DateTime<Utc>,
}

impl Connection {
    /// Whether this kind keeps a secret in the store.
    pub fn needs_secret(kind: ProviderKind) -> bool {
        matches!(kind, ProviderKind::Google | ProviderKind::Microsoft | ProviderKind::Caldav)
    }

    fn validate(&self, secret: Option<&[u8]>) -> Result<()> {
        if self.id.trim().is_empty() || self.id.contains(char::is_whitespace) {
            return Err(CalendarError::Invalid("a connection id may not be blank or hold spaces".into()));
        }
        let has_url = self.url.as_deref().is_some_and(|url| !url.trim().is_empty());
        match self.kind {
            ProviderKind::Caldav if !has_url || self.username.as_deref().is_none_or(|user| user.trim().is_empty()) => {
                return Err(CalendarError::Invalid("a CalDAV connection needs a server URL and a user name".into()));
            }
            ProviderKind::Ics if !has_url => {
                return Err(CalendarError::Invalid("an ICS subscription needs its feed URL".into()));
            }
            _ => {}
        }
        if Self::needs_secret(self.kind) && secret.is_none_or(<[u8]>::is_empty) {
            return Err(CalendarError::Invalid(format!("a {} connection needs its credential", self.kind)));
        }
        Ok(())
    }
}

/// One connection's read that failed; the others still answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadFailure {
    pub connection_id: String,
    pub kind: ProviderKind,
    pub message: String,
}

/// Every connection's events in a window, and the connections that could not be read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarRead {
    /// Sorted by start.
    pub events: Vec<CalendarEvent>,
    pub failures: Vec<ReadFailure>,
}

impl CalendarRead {
    /// Busy time across every connection read, clipped to `window` and merged.
    pub fn busy(&self, window: &TimeWindow) -> Vec<BusyBlock> {
        busy_blocks(&self.events, window)
    }
}

#[derive(Default, Serialize, Deserialize)]
struct RegistryFile {
    #[serde(default)]
    connections: Vec<Connection>,
}

pub struct Registry {
    path: PathBuf,
    connections: Mutex<Vec<Connection>>,
    secrets: Arc<dyn SecretStore>,
    http: Arc<dyn HttpClient>,
}

impl Registry {
    /// Loads the registry file at `path`; a missing file is an empty registry.
    pub fn open(path: impl Into<PathBuf>, secrets: Arc<dyn SecretStore>, http: Arc<dyn HttpClient>) -> Result<Self> {
        let path = path.into();
        let connections = match std::fs::read(&path) {
            Ok(raw) => serde_json::from_slice::<RegistryFile>(&raw)
                .map_err(|error| CalendarError::Parse(format!("{}: {error}", path.display())))?
                .connections,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            path,
            connections: Mutex::new(connections),
            secrets,
            http,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn secrets(&self) -> Arc<dyn SecretStore> {
        self.secrets.clone()
    }

    pub fn http(&self) -> Arc<dyn HttpClient> {
        self.http.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Connection>> {
        self.connections.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn connections(&self) -> Vec<Connection> {
        self.lock().clone()
    }

    pub fn get(&self, id: &str) -> Option<Connection> {
        self.lock().iter().find(|connection| connection.id == id).cloned()
    }

    /// The first free `<kind>-<n>` id.
    pub fn next_id(&self, kind: ProviderKind) -> String {
        let connections = self.lock();
        (1..)
            .map(|n| format!("{kind}-{n}"))
            .find(|id| connections.iter().all(|connection| &connection.id != id))
            .unwrap_or_else(|| format!("{kind}-0"))
    }

    /// Adds `connection`, its secret stored first. Refuses a taken id or missing fields.
    pub fn add(&self, connection: Connection, secret: Option<&[u8]>) -> Result<()> {
        connection.validate(secret)?;
        let mut connections = self.lock();
        if connections.iter().any(|existing| existing.id == connection.id) {
            return Err(CalendarError::Invalid(format!("{} is already connected", connection.id)));
        }
        let account = secret_account(&connection.id);
        if let Some(secret) = secret {
            self.secrets.store(&account, secret)?;
        }
        let mut next = connections.clone();
        next.push(connection);
        if let Err(error) = write_file(&self.path, &next) {
            if secret.is_some() {
                // Keep no orphan credential; the write error is the one to report.
                let _ = self.secrets.delete(&account);
            }
            return Err(error);
        }
        *connections = next;
        Ok(())
    }

    /// Removes a connection and its secret. `Ok(false)` when there was none.
    pub fn remove(&self, id: &str) -> Result<bool> {
        let mut connections = self.lock();
        let Some(index) = connections.iter().position(|connection| connection.id == id) else {
            return Ok(false);
        };
        let mut next = connections.clone();
        let removed = next.remove(index);
        write_file(&self.path, &next)?;
        *connections = next;
        if Connection::needs_secret(removed.kind) {
            self.secrets.delete(&secret_account(id))?;
        }
        Ok(true)
    }

    /// The provider behind `connection`.
    pub fn provider(&self, connection: &Connection) -> Result<Box<dyn CalendarProvider>> {
        let id = connection.id.as_str();
        let calendars = connection.calendars.clone();
        let url = connection.url.clone().unwrap_or_default();
        Ok(match connection.kind {
            ProviderKind::Google => Box::new(GoogleCalendar::new(id, calendars, self.secrets.clone(), self.http.clone())),
            ProviderKind::Microsoft => {
                Box::new(MicrosoftCalendar::new(id, calendars, self.secrets.clone(), self.http.clone()))
            }
            ProviderKind::Caldav => Box::new(CaldavCalendar::new(
                id,
                &url,
                connection.username.as_deref().unwrap_or_default(),
                calendars,
                self.secrets.clone(),
                self.http.clone(),
            )),
            ProviderKind::Ics => Box::new(IcsSubscription::new(id, &url, self.http.clone())?),
            ProviderKind::Eventkit => Box::new(EventKitCalendar::new(id, calendars)),
        })
    }

    /// The provider to make one write with. Call it only for an action the owner approved;
    /// a read-only connection is refused.
    pub fn writer(&self, id: &str) -> Result<Box<dyn CalendarProvider>> {
        let connection = self
            .get(id)
            .ok_or_else(|| CalendarError::NotConnected(format!("no calendar connection {id}")))?;
        let provider = self.provider(&connection)?;
        if !provider.writable() {
            return Err(CalendarError::ReadOnly(format!("{id} cannot be written to")));
        }
        Ok(provider)
    }

    /// Every connection's events in `window`. One connection failing does not fail the read.
    pub async fn read(&self, window: &TimeWindow) -> CalendarRead {
        let mut read = CalendarRead::default();
        for connection in self.connections() {
            let result = match self.provider(&connection) {
                Ok(provider) => provider.list_events(window).await,
                Err(error) => Err(error),
            };
            match result {
                Ok(events) => read.events.extend(events),
                Err(error) => read.failures.push(ReadFailure {
                    connection_id: connection.id.clone(),
                    kind: connection.kind,
                    message: error.to_string(),
                }),
            }
        }
        read.events.sort_by(|a, b| (a.start, &a.connection_id, &a.event_id).cmp(&(b.start, &b.connection_id, &b.event_id)));
        read
    }
}

/// Writes the registry atomically: a sibling temporary file renamed over the old one.
fn write_file(path: &Path, connections: &[Connection]) -> Result<()> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let body = serde_json::to_vec_pretty(&RegistryFile {
        connections: connections.to_vec(),
    })?;
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    std::fs::write(&temp, body)?;
    std::fs::rename(&temp, path)?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::http::FixtureHttp;
    use crate::secrets::MemorySecretStore;
    use chrono::TimeZone;

    /// A fresh path under the OS temp dir, removed by [`Scratch`]'s drop.
    pub(crate) struct Scratch(pub PathBuf);

    impl Scratch {
        pub(crate) fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("ferryx-calendar-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Self(dir)
        }

        pub(crate) fn file(&self) -> PathBuf {
            self.0.join("calendars.json")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn connection(id: &str, kind: ProviderKind, url: Option<&str>) -> Connection {
        Connection {
            id: id.into(),
            kind,
            label: id.into(),
            url: url.map(str::to_owned),
            username: None,
            calendars: Vec::new(),
            created_at: Utc.with_ymd_and_hms(2026, 12, 10, 0, 0, 0).unwrap(),
        }
    }

    fn day() -> TimeWindow {
        TimeWindow::new(
            Utc.with_ymd_and_hms(2026, 12, 10, 0, 0, 0).unwrap(),
            Utc.with_ymd_and_hms(2026, 12, 11, 0, 0, 0).unwrap(),
        )
    }

    #[test]
    fn connections_persist_without_their_secrets() {
        let scratch = Scratch::new("persist");
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let http: Arc<dyn HttpClient> = Arc::new(FixtureHttp::new());
        let registry = Registry::open(scratch.file(), secrets.clone(), http.clone()).unwrap();
        assert!(registry.connections().is_empty());
        let mut caldav = connection("caldav-1", ProviderKind::Caldav, Some("https://caldav.icloud.com/"));
        caldav.username = Some("owner@icloud.com".into());
        registry.add(caldav.clone(), Some(b"app-pw")).unwrap();
        assert_eq!(registry.next_id(ProviderKind::Caldav), "caldav-2");
        assert!(registry.add(caldav.clone(), Some(b"app-pw")).is_err(), "a taken id is refused");

        let file = std::fs::read_to_string(scratch.file()).unwrap();
        assert!(file.contains("owner@icloud.com") && !file.contains("app-pw"));
        let reopened = Registry::open(scratch.file(), secrets.clone(), http).unwrap();
        assert_eq!(reopened.connections(), vec![caldav]);

        assert!(reopened.remove("caldav-1").unwrap());
        assert!(!reopened.remove("caldav-1").unwrap());
        assert_eq!(secrets.load(&secret_account("caldav-1")).unwrap(), None);
    }

    #[test]
    fn incomplete_connections_are_refused() {
        let scratch = Scratch::new("refused");
        let registry = Registry::open(scratch.file(), Arc::new(MemorySecretStore::new()), Arc::new(FixtureHttp::new())).unwrap();
        let no_user = connection("caldav-1", ProviderKind::Caldav, Some("https://x/"));
        assert!(matches!(registry.add(no_user, Some(b"pw")), Err(CalendarError::Invalid(_))));
        let no_url = connection("ics-1", ProviderKind::Ics, None);
        assert!(registry.add(no_url, None).is_err());
        let no_token = connection("google-1", ProviderKind::Google, None);
        assert!(registry.add(no_token, None).is_err());
        assert!(!scratch.file().exists(), "nothing was written");
    }

    #[tokio::test]
    async fn a_read_collects_every_connection_and_reports_failures() {
        let scratch = Scratch::new("read");
        let http = Arc::new(FixtureHttp::new().on("GET", "https://example.com/team.ics", 200, include_str!("../tests/fixtures/feed.ics")));
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let registry = Registry::open(scratch.file(), secrets.clone(), http).unwrap();
        registry
            .add(connection("ics-1", ProviderKind::Ics, Some("webcal://example.com/team.ics")), None)
            .unwrap();
        registry.add(connection("google-1", ProviderKind::Google, None), Some(b"{}")).unwrap();
        let read = registry.read(&day()).await;
        assert!(read.events.iter().any(|event| event.event_id == "review-1"));
        assert!(read.events.windows(2).all(|pair| pair[0].start <= pair[1].start));
        assert_eq!(read.failures.len(), 1);
        assert_eq!(read.failures[0].connection_id, "google-1");
        let busy = read.busy(&day());
        assert!(busy.iter().all(|block| block.start >= day().start && block.end <= day().end));
        assert!(!busy.is_empty());

        assert!(matches!(registry.writer("ics-1"), Err(CalendarError::ReadOnly(_))));
        assert!(matches!(registry.writer("nope"), Err(CalendarError::NotConnected(_))));
        assert!(registry.writer("google-1").is_ok());
    }
}
