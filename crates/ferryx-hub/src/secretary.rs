//! The owner's secretary (supervisor track T6): reminders, watches and scheduled owner jobs, a
//! morning brief and an away digest, and calendar reads and owner-approved calendar writes.
//!
//! - The model reads the owner's words and fills in typed, closed work actions
//!   ([`tools::parse`]); the hub validates them, fixes their times in the owner's time zone
//!   (`FERRYX_HUB_OWNER_TIMEZONE`, default `Asia/Seoul`) and stores them
//!   (`secretary_jobs`, migration 0081) with the conversation the owner asked in.
//! - One daemon timer ([`runner::serve`]) sleeps until the next due job or brief and wakes on a
//!   new job. Reminders, scheduled jobs and watches run with zero model tokens: a watch is a
//!   plain probe ([`watch::Probe`]) until it fires, and firing is a fixed message.
//! - Every occurrence is claimed once ([`store::claim_in`]), so a restart never repeats one.
//!   An occurrence handled 60 s or more after it was due is skipped with a note instead.
//! - Deliveries go back where the owner asked, on the goal-report paths: the app transcript, or
//!   the bound Slack, Discord or Telegram conversation through the report gate and outbox.
//! - The brief and the away digest are assembled from the hub's tables and the calendars
//!   ([`brief`]); at most one model call may rephrase them ([`brief::BriefPhraser`], off unless
//!   installed and enabled).
//! - Calendar writes happen only after the owner approves a proposal in a later message of his
//!   own that names it ([`handle`]); the model can propose, never write.
//! - With a [`ProjectBrief`] installed, the morning brief ends with a Projects section, and the
//!   project assistant's extra brief windows send that section alone, only when it has one.
pub mod brief;
pub mod cli;
pub mod deliver;
pub mod handle;
pub mod instructions;
pub mod runner;
pub mod store;
pub mod tools;
pub mod watch;

use std::sync::{Arc, LazyLock, RwLock};

use chrono::{DateTime, NaiveTime, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

pub use handle::{handle, handle_installed};
pub use tools::{is_action, parse, SecretaryCall};

/// The owner time zone when none is configured.
pub const DEFAULT_TIMEZONE: Tz = chrono_tz::Asia::Seoul;
/// An occurrence handled this late or later is skipped with a note.
pub const LATE_SKIP: chrono::TimeDelta = chrono::TimeDelta::seconds(60);
/// `secretary_state` key of the stored [`Settings`].
pub const SETTINGS_KEY: &str = "settings";

/// The owner's time zone: `FERRYX_HUB_OWNER_TIMEZONE` (environment, then the hub env file), or
/// [`DEFAULT_TIMEZONE`].
pub fn owner_timezone() -> Tz {
    crate::hub_env::var("FERRYX_HUB_OWNER_TIMEZONE")
        .ok()
        .and_then(|name| name.trim().parse::<Tz>().ok())
        .unwrap_or(DEFAULT_TIMEZONE)
}

/// Where the brief and the away digest go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BriefTarget {
    /// The owner's home conversation on the home chat platform.
    Home,
    /// The app transcript.
    App,
    /// Both.
    Both,
}

/// Owner settings of the secretary. Stored in `secretary_state`; edited with
/// `ferryx-cli secretary settings`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct Settings {
    /// Turns every secretary timer off (stored jobs are kept, nothing fires).
    pub enabled: bool,
    pub brief_enabled: bool,
    /// Local `HH:MM` of the morning brief.
    pub brief_time: String,
    pub away_enabled: bool,
    /// Owner silence, in hours, after which his return gets an away digest.
    pub away_hours: u32,
    pub brief_target: BriefTarget,
    /// Let one model call rephrase the brief when a phraser is installed.
    pub phrase: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            brief_enabled: true,
            brief_time: "08:30".into(),
            away_enabled: true,
            away_hours: 3,
            brief_target: BriefTarget::Both,
            phrase: false,
        }
    }
}

impl Settings {
    pub fn brief_time(&self) -> NaiveTime {
        NaiveTime::parse_from_str(self.brief_time.trim(), "%H:%M")
            .unwrap_or_else(|_| NaiveTime::from_hms_opt(8, 30, 0).unwrap_or(NaiveTime::MIN))
    }

    pub fn validate(&self) -> Result<(), String> {
        NaiveTime::parse_from_str(self.brief_time.trim(), "%H:%M")
            .map_err(|_| format!("briefTime {:?} is not HH:MM", self.brief_time))?;
        if !(1..=72).contains(&self.away_hours) {
            return Err("awayHours must be 1 to 72".into());
        }
        Ok(())
    }
}

/// The stored settings, defaults for anything unset. `FERRYX_HUB_SECRETARY=off` turns the
/// secretary off whatever is stored.
pub async fn settings(pool: &SqlitePool) -> Settings {
    let mut settings = match store::state_get(pool, SETTINGS_KEY).await {
        Ok(Some(text)) => serde_json::from_str(&text).unwrap_or_else(|error| {
            tracing::warn!(%error, "stored secretary settings are unreadable; using defaults");
            Settings::default()
        }),
        Ok(None) => Settings::default(),
        Err(error) => {
            tracing::warn!(%error, "secretary settings were not read; using defaults");
            Settings::default()
        }
    };
    if crate::hub_env::var("FERRYX_HUB_SECRETARY")
        .is_ok_and(|value| matches!(value.trim(), "0" | "off" | "false" | "no"))
    {
        settings.enabled = false;
    }
    settings
}

pub async fn save_settings(pool: &SqlitePool, settings: &Settings) -> crate::error::Result<()> {
    settings
        .validate()
        .map_err(crate::error::HubError::config)?;
    let text = serde_json::to_string(settings)
        .map_err(|error| crate::error::HubError::message(error.to_string()))?;
    store::state_set(pool, SETTINGS_KEY, &text, chrono::Utc::now()).await?;
    poke();
    Ok(())
}

/// Applies `ferryx-cli secretary settings` flags (`--brief on|off`, `--brief-time HH:MM`,
/// `--away on|off`, `--away-hours N`, `--target home|app|both`, `--phrase on|off`,
/// `--enabled on|off`) to `current`.
pub fn apply_settings_flags(current: &Settings, flags: &[String]) -> Result<Settings, String> {
    let mut next = current.clone();
    let mut words = flags.iter();
    let switch = |value: Option<&String>, flag: &str| -> Result<bool, String> {
        match value.map(|value| value.trim()) {
            Some("on" | "true" | "yes" | "1") => Ok(true),
            Some("off" | "false" | "no" | "0") => Ok(false),
            _ => Err(format!("{flag} takes on or off")),
        }
    };
    while let Some(flag) = words.next() {
        match flag.as_str() {
            "--enabled" => next.enabled = switch(words.next(), flag)?,
            "--brief" => next.brief_enabled = switch(words.next(), flag)?,
            "--away" => next.away_enabled = switch(words.next(), flag)?,
            "--phrase" => next.phrase = switch(words.next(), flag)?,
            "--brief-time" => {
                next.brief_time = words
                    .next()
                    .ok_or("--brief-time takes HH:MM")?
                    .trim()
                    .to_owned()
            }
            "--away-hours" => {
                next.away_hours = words
                    .next()
                    .and_then(|hours| hours.trim().parse().ok())
                    .ok_or("--away-hours takes a number of hours")?
            }
            "--target" => {
                next.brief_target = match words.next().map(|value| value.trim()) {
                    Some("home") => BriefTarget::Home,
                    Some("app") => BriefTarget::App,
                    Some("both") => BriefTarget::Both,
                    _ => return Err("--target takes home, app or both".into()),
                }
            }
            other => return Err(format!("unknown flag {other}")),
        }
    }
    next.validate()?;
    Ok(next)
}

/// Which brief a Projects section is written for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectBriefKind {
    /// The end of the morning brief.
    Morning,
    /// An extra project brief window at this owner-local time.
    Extra(NaiveTime),
}

/// The Projects section of one brief, the held brief items it carries and, opaque to the
/// secretary, the writer's hash of the standing inputs it was written from (handed back to
/// [`ProjectBrief::delivered`] once the brief was sent).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSection {
    pub text: String,
    pub item_ids: Vec<i64>,
    #[serde(default)]
    pub inputs_hash: Option<String>,
}

/// Writes the Projects section of a brief (the project assistant,
/// [`crate::supervisor::assistant::AssistantBrief`]).
#[async_trait::async_trait]
pub trait ProjectBrief: Send + Sync {
    /// The section for a brief of `kind` at `now`, or `None` when there is nothing to say (or it
    /// could not be written).
    async fn projects(&self, kind: ProjectBriefKind, now: DateTime<Utc>) -> Option<ProjectSection>;
    /// Marks `section` as carried by a brief of `kind` the owner was sent at `now`.
    async fn delivered(
        &self,
        kind: ProjectBriefKind,
        section: &ProjectSection,
        now: DateTime<Utc>,
    ) -> crate::error::Result<()>;
}

/// What the secretary reads with: probes, the calendars, the optional brief phraser, the
/// optional Projects section writer.
#[derive(Clone)]
pub struct Deps {
    pub probe: Arc<dyn watch::Probe>,
    pub calendar: Option<Arc<ferryx_calendar::Registry>>,
    pub phraser: Option<Arc<dyn brief::BriefPhraser>>,
    pub projects: Option<Arc<dyn ProjectBrief>>,
}

impl Default for Deps {
    fn default() -> Self {
        Self {
            probe: Arc::new(watch::SystemProbe::default()),
            calendar: None,
            phraser: None,
            projects: None,
        }
    }
}

static INSTALLED: LazyLock<RwLock<Option<Deps>>> = LazyLock::new(|| RwLock::new(None));

/// Installs the daemon's dependencies (the calendar registry over the OS keystore). Until then
/// the secretary runs with [`Deps::default`]: no calendar.
pub fn install(deps: Deps) {
    *INSTALLED
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(deps);
}

pub fn installed() -> Deps {
    INSTALLED
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .unwrap_or_default()
}

fn wake() -> &'static tokio::sync::Notify {
    static WAKE: LazyLock<tokio::sync::Notify> = LazyLock::new(tokio::sync::Notify::new);
    &WAKE
}

/// Wakes the timer: a job was stored or the settings changed.
pub fn poke() {
    wake().notify_one();
}

#[cfg(test)]
pub(crate) mod tests_support {
    use std::path::PathBuf;
    use std::sync::Arc;

    /// Removes the registry file when the test ends.
    pub(crate) struct TempFile(pub PathBuf);

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    pub(crate) const FEED: &str = "https://cal.example.test/feed.ics";

    /// A registry with one ICS subscription answered by `body` from a recorded fixture.
    pub(crate) fn ics_registry(body: &str) -> (ferryx_calendar::Registry, TempFile) {
        let path =
            std::env::temp_dir().join(format!("ferryx-secretary-{}.json", uuid::Uuid::new_v4()));
        let http = Arc::new(ferryx_calendar::FixtureHttp::new().on("GET", FEED, 200, body));
        let registry = ferryx_calendar::Registry::new(
            path.clone(),
            Arc::new(ferryx_calendar::MemorySecretStore::new()),
            http,
        );
        registry
            .add(
                ferryx_calendar::Connection {
                    id: "ics-test".into(),
                    provider: ferryx_calendar::ProviderKind::Ics,
                    label: "Test feed".into(),
                    url: Some(FEED.into()),
                    username: None,
                    calendars: Vec::new(),
                    created_at: chrono::Utc::now(),
                },
                None,
            )
            .expect("the test registry stores its connection");
        (registry, TempFile(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_flags_edit_and_validate() {
        let base = Settings::default();
        assert_eq!(
            base.brief_time(),
            NaiveTime::from_hms_opt(8, 30, 0).unwrap()
        );
        let words = |text: &str| {
            text.split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let next = apply_settings_flags(
            &base,
            &words("--brief off --brief-time 07:45 --away-hours 4 --target app"),
        )
        .unwrap();
        assert!(!next.brief_enabled);
        assert_eq!(
            next.brief_time(),
            NaiveTime::from_hms_opt(7, 45, 0).unwrap()
        );
        assert_eq!(next.away_hours, 4);
        assert_eq!(next.brief_target, BriefTarget::App);
        assert!(apply_settings_flags(&base, &words("--brief-time 25:00")).is_err());
        assert!(apply_settings_flags(&base, &words("--away-hours 0")).is_err());
        assert!(apply_settings_flags(&base, &words("--brief maybe")).is_err());
        assert!(apply_settings_flags(&base, &words("--volume 11")).is_err());
    }

    #[tokio::test]
    async fn settings_round_trip_through_the_store() {
        let pool = crate::storage::memory().await.unwrap();
        assert_eq!(settings(&pool).await, Settings::default());
        let changed = Settings {
            away_enabled: false,
            ..Settings::default()
        };
        save_settings(&pool, &changed).await.unwrap();
        assert_eq!(settings(&pool).await, changed);
        // The owner time zone defaults to Seoul.
        assert_eq!(DEFAULT_TIMEZONE.name(), "Asia/Seoul");
    }
}
