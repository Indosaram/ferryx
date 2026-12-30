//! The owner's calendar connections: non-secret metadata in one JSON file, every token or
//! password in the [`SecretStore`].
//!
//! The file is read on every call, so a connection `ferryx-cli` adds is seen by the hub daemon
//! at once. [`Registry::connections`], [`Registry::add`] and [`Registry::remove`] do synchronous
//! file I/O; an async caller runs them on a blocking thread. [`Registry::events_in`] reads the
//! file once and then only touches the network.
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::http::{HttpClient, ReqwestHttp};
use crate::model::{
    busy_blocks, BusyBlock, CalendarError, CalendarEvent, ProviderKind, Result, TimeWindow,
};
use crate::provider::CalendarProvider;
use crate::providers::{
    caldav::CaldavCalendar, eventkit::EventKitCalendar, google::GoogleCalendar,
};
use crate::providers::{ics::IcsSubscription, microsoft::MicrosoftCalendar};
use crate::secrets::{secret_account, FileSecretStore, SecretStore};

/// The registry file name under a data directory ([`Registry::open_default`]).
pub const REGISTRY_FILE: &str = "calendars.json";
/// The secret directory under a data directory ([`Registry::open_default`]).
pub const SECRET_DIR: &str = "calendar-secrets";

/// One connected calendar account or feed. Holds no secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    /// `<provider>-<n>` (`google-1`): unique, lowercase letters, digits and `-` only.
    pub id: String,
    pub provider: ProviderKind,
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
    /// Whether this provider keeps a secret in the store.
    pub fn needs_secret(provider: ProviderKind) -> bool {
        matches!(
            provider,
            ProviderKind::Google | ProviderKind::Microsoft | ProviderKind::Caldav
        )
    }

    fn validate(&self, secret: Option<&[u8]>) -> Result<()> {
        let id_ok = !self.id.is_empty()
            && self
                .id
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-');
        if !id_ok {
            return Err(CalendarError::Invalid(
                "a connection id holds only lowercase letters, digits and `-`".into(),
            ));
        }
        let has_url = self
            .url
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty());
        match self.provider {
            ProviderKind::Caldav
                if !has_url
                    || self
                        .username
                        .as_deref()
                        .is_none_or(|user| user.trim().is_empty()) =>
            {
                return Err(CalendarError::Invalid(
                    "a CalDAV connection needs a server URL and a user name".into(),
                ));
            }
            ProviderKind::Ics if !has_url => {
                return Err(CalendarError::Invalid(
                    "an ICS subscription needs its feed URL".into(),
                ));
            }
            _ => {}
        }
        if Self::needs_secret(self.provider) && secret.is_none_or(<[u8]>::is_empty) {
            return Err(CalendarError::Invalid(format!(
                "a {} connection needs its credential",
                self.provider
            )));
        }
        Ok(())
    }
}

/// Every connection's events in a window, and the connections that could not be read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CalendarRead {
    /// Sorted by start.
    pub events: Vec<CalendarEvent>,
    /// `(connection id, error)`; the other connections still answered.
    pub failures: Vec<(String, CalendarError)>,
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
    /// Serializes this process's read-modify-write of the file.
    writing: Mutex<()>,
    secrets: Arc<dyn SecretStore>,
    http: Arc<dyn HttpClient>,
}

impl Registry {
    /// A registry over the file at `path` (missing is empty). Nothing is read yet.
    pub fn new(path: PathBuf, secrets: Arc<dyn SecretStore>, http: Arc<dyn HttpClient>) -> Self {
        Self {
            path,
            writing: Mutex::new(()),
            secrets,
            http,
        }
    }

    /// The production registry of the hub daemon and `ferryx-cli`: `<data_dir>/calendars.json`,
    /// secrets in owner-only files under `<data_dir>/calendar-secrets/`, HTTP over rustls.
    pub fn open_default(data_dir: &Path) -> Result<Self> {
        let http = ReqwestHttp::try_new()?;
        Ok(Self::new(
            data_dir.join(REGISTRY_FILE),
            Arc::new(FileSecretStore::new(data_dir.join(SECRET_DIR))),
            Arc::new(http),
        ))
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

    pub fn connections(&self) -> Result<Vec<Connection>> {
        match std::fs::read(&self.path) {
            Ok(raw) => Ok(serde_json::from_slice::<RegistryFile>(&raw)
                .map_err(|error| CalendarError::Parse(format!("{}: {error}", self.path.display())))?
                .connections),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn get(&self, id: &str) -> Result<Option<Connection>> {
        Ok(self
            .connections()?
            .into_iter()
            .find(|connection| connection.id == id))
    }

    /// The first free `<provider>-<n>` id.
    pub fn next_id(&self, provider: ProviderKind) -> Result<String> {
        let connections = self.connections()?;
        Ok((1..)
            .map(|n| format!("{provider}-{n}"))
            .find(|id| connections.iter().all(|connection| &connection.id != id))
            .unwrap_or_else(|| format!("{provider}-0")))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.writing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Adds `connection`, its secret stored first. Refuses a taken id or missing fields.
    pub fn add(&self, connection: Connection, secret: Option<&[u8]>) -> Result<()> {
        connection.validate(secret)?;
        let _writing = self.lock();
        let mut connections = self.connections()?;
        if connections
            .iter()
            .any(|existing| existing.id == connection.id)
        {
            return Err(CalendarError::Invalid(format!(
                "{} is already connected",
                connection.id
            )));
        }
        let account = secret_account(&connection.id);
        if let Some(secret) = secret {
            self.secrets.store(&account, secret)?;
        }
        connections.push(connection);
        if let Err(error) = write_file(&self.path, &connections) {
            if secret.is_some() {
                // Keep no orphan credential; the write error is the one to report.
                let _ = self.secrets.delete(&account);
            }
            return Err(error);
        }
        Ok(())
    }

    /// Removes a connection and its secret. `Ok(false)` when there was none.
    pub fn remove(&self, id: &str) -> Result<bool> {
        let _writing = self.lock();
        let mut connections = self.connections()?;
        let Some(index) = connections
            .iter()
            .position(|connection| connection.id == id)
        else {
            return Ok(false);
        };
        let removed = connections.remove(index);
        write_file(&self.path, &connections)?;
        if Connection::needs_secret(removed.provider) {
            self.secrets.delete(&secret_account(id))?;
        }
        Ok(true)
    }

    /// The provider of connection `connection_id`. Its write methods are for an action the
    /// owner approved only; a read-only source answers them with [`CalendarError::ReadOnly`].
    pub fn provider(&self, connection_id: &str) -> Result<Arc<dyn CalendarProvider>> {
        let connection = self.get(connection_id)?.ok_or_else(|| {
            CalendarError::NotConnected(format!("no calendar connection {connection_id}"))
        })?;
        self.provider_of(&connection)
    }

    fn provider_of(&self, connection: &Connection) -> Result<Arc<dyn CalendarProvider>> {
        let id = connection.id.as_str();
        let calendars = connection.calendars.clone();
        let url = connection.url.clone().unwrap_or_default();
        Ok(match connection.provider {
            ProviderKind::Google => Arc::new(GoogleCalendar::new(
                id,
                calendars,
                self.secrets.clone(),
                self.http.clone(),
            )),
            ProviderKind::Microsoft => Arc::new(MicrosoftCalendar::new(
                id,
                calendars,
                self.secrets.clone(),
                self.http.clone(),
            )),
            ProviderKind::Caldav => Arc::new(CaldavCalendar::new(
                id,
                &url,
                connection.username.as_deref().unwrap_or_default(),
                calendars,
                self.secrets.clone(),
                self.http.clone(),
            )),
            ProviderKind::Ics => Arc::new(IcsSubscription::new(id, &url, self.http.clone())?),
            ProviderKind::Eventkit => Arc::new(EventKitCalendar::new(id, calendars)),
        })
    }

    /// Every connection's events in `window`. One connection failing (or an unreadable
    /// registry file, reported under the id `registry`) does not fail the read.
    pub async fn events_in(&self, window: &TimeWindow) -> CalendarRead {
        const MAX_CONCURRENT_ACCOUNTS: usize = 6;
        let mut read = CalendarRead::default();
        let connections = match self.connections() {
            Ok(connections) => connections,
            Err(error) => {
                read.failures.push(("registry".into(), error));
                return read;
            }
        };
        let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_ACCOUNTS));
        let mut join_set = tokio::task::JoinSet::new();
        let mut indexed_failures: Vec<(usize, String, CalendarError)> = Vec::new();
        let window = *window;
        for (idx, connection) in connections.into_iter().enumerate() {
            let conn_id = connection.id.clone();
            match self.provider_of(&connection) {
                Ok(provider) => {
                    let permit_sem = Arc::clone(&semaphore);
                    join_set.spawn(async move {
                        let _permit = permit_sem.acquire_owned().await;
                        let result = provider.list_events(&window).await;
                        (idx, conn_id, result)
                    });
                }
                Err(error) => indexed_failures.push((idx, conn_id, error)),
            }
        }
        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok((_, _, Ok(events))) => read.events.extend(events),
                Ok((idx, conn_id, Err(error))) => indexed_failures.push((idx, conn_id, error)),
                Err(join_err) => indexed_failures.push((
                    usize::MAX,
                    "registry".into(),
                    CalendarError::Invalid(join_err.to_string()),
                )),
            }
        }
        indexed_failures.sort_by_key(|(idx, _, _)| *idx);
        read.failures = indexed_failures
            .into_iter()
            .map(|(_, id, err)| (id, err))
            .collect();
        read.events.sort_by(|a, b| {
            (a.start, &a.connection_id, &a.event_id).cmp(&(b.start, &b.connection_id, &b.event_id))
        });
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
    temp.push(format!(".tmp-{}", std::process::id()));
    let temp = PathBuf::from(temp);
    std::fs::write(&temp, body)?;
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::http::FixtureHttp;
    use crate::secrets::MemorySecretStore;
    use chrono::TimeZone;

    /// A fresh directory under the OS temp dir, removed on drop.
    pub(crate) struct Scratch(pub PathBuf);

    impl Scratch {
        pub(crate) fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("ferryx-calendar-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Self(dir)
        }

        pub(crate) fn file(&self) -> PathBuf {
            self.0.join(REGISTRY_FILE)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn connection(id: &str, provider: ProviderKind, url: Option<&str>) -> Connection {
        Connection {
            id: id.into(),
            provider,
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
        let registry = Registry::new(scratch.file(), secrets.clone(), http.clone());
        assert!(registry.connections().unwrap().is_empty());
        let mut caldav = connection(
            "caldav-1",
            ProviderKind::Caldav,
            Some("https://caldav.icloud.com/"),
        );
        caldav.username = Some("owner@icloud.com".into());
        registry.add(caldav.clone(), Some(b"app-pw")).unwrap();
        assert_eq!(registry.next_id(ProviderKind::Caldav).unwrap(), "caldav-2");
        assert!(
            registry.add(caldav.clone(), Some(b"app-pw")).is_err(),
            "a taken id is refused"
        );

        let file = std::fs::read_to_string(scratch.file()).unwrap();
        assert!(
            file.contains("owner@icloud.com")
                && file.contains("\"provider\": \"caldav\"")
                && !file.contains("app-pw")
        );
        let other_process = Registry::new(scratch.file(), secrets.clone(), http);
        assert_eq!(other_process.connections().unwrap(), vec![caldav]);

        assert!(other_process.remove("caldav-1").unwrap());
        assert!(
            !registry.remove("caldav-1").unwrap(),
            "the other handle sees the removal"
        );
        assert_eq!(secrets.load(&secret_account("caldav-1")).unwrap(), None);
    }

    #[test]
    fn incomplete_connections_are_refused() {
        let scratch = Scratch::new("refused");
        let registry = Registry::new(
            scratch.file(),
            Arc::new(MemorySecretStore::new()),
            Arc::new(FixtureHttp::new()),
        );
        let no_user = connection("caldav-1", ProviderKind::Caldav, Some("https://x/"));
        assert!(matches!(
            registry.add(no_user, Some(b"pw")),
            Err(CalendarError::Invalid(_))
        ));
        assert!(registry
            .add(connection("ics-1", ProviderKind::Ics, None), None)
            .is_err());
        assert!(registry
            .add(connection("google-1", ProviderKind::Google, None), None)
            .is_err());
        assert!(registry
            .add(connection("../x", ProviderKind::Eventkit, None), None)
            .is_err());
        assert!(!scratch.file().exists(), "nothing was written");
    }

    #[test]
    fn open_default_keeps_secrets_in_owner_only_files() {
        let scratch = Scratch::new("default");
        let registry = Registry::open_default(&scratch.0).unwrap();
        let mut caldav = connection(
            "caldav-1",
            ProviderKind::Caldav,
            Some("https://caldav.icloud.com/"),
        );
        caldav.username = Some("me".into());
        registry.add(caldav, Some(b"pw")).unwrap();
        assert!(scratch.0.join(REGISTRY_FILE).exists());
        assert_eq!(
            std::fs::read(scratch.0.join(SECRET_DIR).join("calendar_caldav-1")).unwrap(),
            b"pw"
        );
    }

    #[tokio::test]
    async fn a_read_collects_every_connection_and_reports_failures() {
        let scratch = Scratch::new("read");
        let http = Arc::new(FixtureHttp::new().on(
            "GET",
            "https://example.com/team.ics",
            200,
            include_str!("../tests/fixtures/feed.ics"),
        ));
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let registry = Registry::new(scratch.file(), secrets.clone(), http);
        registry
            .add(
                connection(
                    "ics-1",
                    ProviderKind::Ics,
                    Some("webcal://example.com/team.ics"),
                ),
                None,
            )
            .unwrap();
        registry
            .add(
                connection("google-1", ProviderKind::Google, None),
                Some(b"{}"),
            )
            .unwrap();
        let read = registry.events_in(&day()).await;
        assert!(read.events.iter().any(|event| event.event_id == "review-1"));
        assert!(read
            .events
            .windows(2)
            .all(|pair| pair[0].start <= pair[1].start));
        assert_eq!(read.failures.len(), 1);
        assert_eq!(read.failures[0].0, "google-1");
        assert!(matches!(read.failures[0].1, CalendarError::Auth(_)));
        let busy = read.busy(&day());
        assert!(!busy.is_empty());
        assert!(busy
            .iter()
            .all(|block| block.start >= day().start && block.end <= day().end));

        let feed = registry.provider("ics-1").unwrap();
        assert!(!feed.writable());
        assert!(matches!(
            feed.delete_event("review-1").await,
            Err(CalendarError::ReadOnly(_))
        ));
        assert!(matches!(
            registry.provider("nope"),
            Err(CalendarError::NotConnected(_))
        ));
        assert!(registry.provider("google-1").unwrap().writable());
    }
}
