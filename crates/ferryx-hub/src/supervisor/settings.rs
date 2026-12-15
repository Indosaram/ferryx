//! Persisted supervisor settings and the owner enablement check.
//!
//! The settings live in `hub_meta` (key [`SETTINGS_KEY`]) beside the pause flag
//! ([`crate::control::set_paused`]), so they survive a restart and never touch a PTY.
//!
//! Enablement is bound to the owner's home: [`owner_home`] resolves `OMO_HOME`, else
//! `<home>/.omo`. Turning the supervisor on stamps that directory into the settings, and
//! [`is_enabled`] is true only while the running daemon resolves the same directory. A hub
//! database copied to another account or machine therefore starts disabled until its owner
//! turns it on there. `remove_all` is the destructive bulk switch and is off by default; only
//! [`set_remove_all`] turns it on.
//!
//! [`AssistantSettings`] are the project assistant's switch and limits. Settings stored before
//! they existed load with their defaults, and [`set_assistant`] refuses invalid values.
use std::path::Path;

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::error::{HubError, Result};

/// The `hub_meta` key the settings are stored under.
pub const SETTINGS_KEY: &str = "supervisor_settings";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorSettings {
    /// The owner turned the supervisor on (autonomous answers and recovery).
    #[serde(default)]
    pub enabled: bool,
    /// Bulk removal of supervisor-owned work. Off until the owner turns it on.
    #[serde(default)]
    pub remove_all: bool,
    /// The owner home that was current when `enabled` was set.
    #[serde(default)]
    pub owner_home: Option<String>,
    /// The project assistant. It runs only while the supervisor itself is enabled.
    #[serde(default)]
    pub assistant: AssistantSettings,
}

/// Most extra brief windows a day (the morning brief is the first window).
pub const MAX_EXTRA_BRIEF_TIMES: usize = 2;
/// Longest recheck interval, in minutes: one day.
pub const MAX_RECHECK_MINUTES: u32 = 24 * 60;
/// Highest daily model-wake cap the owner may set.
pub const MAX_WAKES_PER_DAY: u32 = 96;

/// The project assistant's switch and limits. Missing fields take the defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AssistantSettings {
    pub enabled: bool,
    /// Safety recheck interval outside quiet hours, in minutes.
    pub recheck_active_minutes: u32,
    /// Safety recheck interval in quiet hours, in minutes.
    pub recheck_quiet_minutes: u32,
    /// Owner-local `HH:MM` times of the project brief windows after the morning brief.
    pub extra_brief_times: Vec<String>,
    /// Most interrupting messages per owner-local day.
    pub max_interrupts_per_day: u32,
    /// Most assistant model wakes per owner-local day.
    pub max_wakes_per_day: u32,
}

impl Default for AssistantSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            recheck_active_minutes: 60,
            recheck_quiet_minutes: 240,
            extra_brief_times: vec!["13:00".into(), "17:00".into()],
            max_interrupts_per_day: 4,
            max_wakes_per_day: 24,
        }
    }
}

impl AssistantSettings {
    /// Refuses recheck intervals outside 1 minute..1 day, more than
    /// [`MAX_EXTRA_BRIEF_TIMES`] brief times, a time that is not `HH:MM` or repeats, a wake
    /// cap outside 1..=[`MAX_WAKES_PER_DAY`], and more interrupts than wakes.
    pub fn validate(&self) -> Result<()> {
        let invalid = |why: String| Err(HubError::config(format!("assistant settings: {why}")));
        for (name, minutes) in [
            ("recheckActiveMinutes", self.recheck_active_minutes),
            ("recheckQuietMinutes", self.recheck_quiet_minutes),
        ] {
            if !(1..=MAX_RECHECK_MINUTES).contains(&minutes) {
                return invalid(format!(
                    "{name} must be 1 to {MAX_RECHECK_MINUTES}, got {minutes}"
                ));
            }
        }
        if self.extra_brief_times.len() > MAX_EXTRA_BRIEF_TIMES {
            return invalid(format!(
                "at most {MAX_EXTRA_BRIEF_TIMES} extra brief times, got {}",
                self.extra_brief_times.len()
            ));
        }
        for (index, time) in self.extra_brief_times.iter().enumerate() {
            if !is_hh_mm(time) {
                return invalid(format!("brief time {time:?} is not HH:MM (00:00 to 23:59)"));
            }
            if self.extra_brief_times[..index].contains(time) {
                return invalid(format!("brief time {time} is listed twice"));
            }
        }
        if !(1..=MAX_WAKES_PER_DAY).contains(&self.max_wakes_per_day) {
            return invalid(format!(
                "maxWakesPerDay must be 1 to {MAX_WAKES_PER_DAY}, got {}",
                self.max_wakes_per_day
            ));
        }
        if self.max_interrupts_per_day > self.max_wakes_per_day {
            return invalid(format!(
                "maxInterruptsPerDay ({}) cannot exceed maxWakesPerDay ({})",
                self.max_interrupts_per_day, self.max_wakes_per_day
            ));
        }
        Ok(())
    }
}

/// `HH:MM` with two digits each, hour 00-23 and minute 00-59.
fn is_hh_mm(time: &str) -> bool {
    let bytes = time.as_bytes();
    let two = |at: usize| {
        let (tens, ones) = (bytes[at], bytes[at + 1]);
        if tens.is_ascii_digit() && ones.is_ascii_digit() {
            Some(u32::from(tens - b'0') * 10 + u32::from(ones - b'0'))
        } else {
            None
        }
    };
    bytes.len() == 5
        && bytes[2] == b':'
        && matches!((two(0), two(3)), (Some(hour), Some(minute)) if hour < 24 && minute < 60)
}

/// `value` trimmed, or `None` when it is absent or blank.
fn non_blank(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// The owner's home directory: `omo_home` when set, else `<home>/.omo`. Blank values count as
/// unset; `None` when neither names a directory.
pub fn owner_home(omo_home: Option<&str>, home: Option<&str>) -> Option<String> {
    if let Some(dir) = non_blank(omo_home) {
        return Some(dir.to_owned());
    }
    non_blank(home).map(|home| Path::new(home).join(".omo").to_string_lossy().into_owned())
}

/// [`owner_home`] from this process: `OMO_HOME`, else `HOME` (or `USERPROFILE` on Windows).
pub fn current_owner_home() -> Option<String> {
    let omo_home = crate::hub_env::var("OMO_HOME").ok();
    let home = crate::hub_env::var("HOME")
        .ok()
        .or_else(|| crate::hub_env::var("USERPROFILE").ok());
    owner_home(omo_home.as_deref(), home.as_deref())
}

/// The stored settings; a hub that never saved any has the defaults (everything off).
pub async fn load(pool: &SqlitePool) -> Result<SupervisorSettings> {
    let stored: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?1")
        .bind(SETTINGS_KEY)
        .fetch_optional(pool)
        .await?;
    match stored {
        None => Ok(SupervisorSettings::default()),
        Some(text) => serde_json::from_str(&text).map_err(|error| {
            HubError::message(format!("supervisor settings are unreadable: {error}"))
        }),
    }
}

async fn save(pool: &SqlitePool, settings: &SupervisorSettings) -> Result<()> {
    let text =
        serde_json::to_string(settings).map_err(|error| HubError::message(error.to_string()))?;
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(SETTINGS_KEY)
    .bind(text)
    .execute(pool)
    .await?;
    Ok(())
}

/// The owner turns the supervisor on (stamping `owner_home`) or off. Returns the saved settings.
pub async fn set_enabled(
    pool: &SqlitePool,
    enabled: bool,
    owner_home: &str,
) -> Result<SupervisorSettings> {
    let mut settings = load(pool).await?;
    settings.enabled = enabled;
    if enabled {
        settings.owner_home = Some(owner_home.to_owned());
    }
    save(pool, &settings).await?;
    Ok(settings)
}

/// The owner turns bulk removal on or off. Returns the saved settings.
pub async fn set_remove_all(pool: &SqlitePool, remove_all: bool) -> Result<SupervisorSettings> {
    let mut settings = load(pool).await?;
    settings.remove_all = remove_all;
    save(pool, &settings).await?;
    Ok(settings)
}

/// The owner sets the project assistant's switch and limits. Invalid settings are refused and
/// nothing is written. Returns the saved settings.
pub async fn set_assistant(
    pool: &SqlitePool,
    assistant: AssistantSettings,
) -> Result<SupervisorSettings> {
    assistant.validate()?;
    let mut settings = load(pool).await?;
    settings.assistant = assistant;
    save(pool, &settings).await?;
    Ok(settings)
}

/// Whether the supervisor is enabled for the owner whose home is `current_owner_home`.
pub async fn is_enabled(pool: &SqlitePool, current_owner_home: Option<&str>) -> Result<bool> {
    let settings = load(pool).await?;
    Ok(settings.enabled
        && current_owner_home.is_some()
        && settings.owner_home.as_deref() == current_owner_home)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omo_home_wins_and_the_fallback_is_dot_omo_under_home() {
        assert_eq!(
            owner_home(Some("/srv/omo"), Some("/home/a")).as_deref(),
            Some("/srv/omo")
        );
        let fallback = owner_home(None, Some("/home/a")).expect("fallback");
        assert_eq!(Path::new(&fallback), Path::new("/home/a").join(".omo"));
        assert_eq!(
            owner_home(Some("  "), Some("/home/a")),
            owner_home(None, Some("/home/a"))
        );
        assert_eq!(owner_home(None, None), None);
        assert_eq!(owner_home(Some(""), Some("")), None);
    }

    #[tokio::test]
    async fn a_fresh_hub_has_everything_off() {
        let pool = crate::storage::memory().await.expect("hub db");
        let settings = load(&pool).await.unwrap();
        assert!(!settings.enabled);
        assert!(!settings.remove_all, "RemoveAll defaults off");
        assert!(!is_enabled(&pool, Some("/home/a/.omo")).await.unwrap());
    }

    #[tokio::test]
    async fn enablement_holds_only_for_the_owner_home_that_set_it() {
        let pool = crate::storage::memory().await.expect("hub db");
        set_enabled(&pool, true, "/home/a/.omo").await.unwrap();
        assert!(is_enabled(&pool, Some("/home/a/.omo")).await.unwrap());
        assert!(
            !is_enabled(&pool, Some("/home/b/.omo")).await.unwrap(),
            "another owner home is not enabled"
        );
        assert!(
            !is_enabled(&pool, None).await.unwrap(),
            "no resolvable home is not enabled"
        );
        set_enabled(&pool, false, "/home/a/.omo").await.unwrap();
        assert!(!is_enabled(&pool, Some("/home/a/.omo")).await.unwrap());
    }

    #[tokio::test]
    async fn enabling_leaves_remove_all_off_and_the_settings_persist() {
        let pool = crate::storage::memory().await.expect("hub db");
        let saved = set_enabled(&pool, true, "/home/a/.omo").await.unwrap();
        assert!(saved.enabled && !saved.remove_all);
        assert_eq!(load(&pool).await.unwrap(), saved);
        set_remove_all(&pool, true).await.unwrap();
        let after = load(&pool).await.unwrap();
        assert!(
            after.remove_all && after.enabled,
            "the two switches are independent"
        );
    }

    #[tokio::test]
    async fn missing_assistant_settings_take_the_defaults() {
        let pool = crate::storage::memory().await.expect("hub db");
        let stored = r#"{"enabled":true,"removeAll":false,"ownerHome":"/home/a/.omo"}"#;
        sqlx::query("INSERT INTO hub_meta(key, value) VALUES(?1, ?2)")
            .bind(SETTINGS_KEY)
            .bind(stored)
            .execute(&pool)
            .await
            .unwrap();
        let loaded = load(&pool).await.unwrap();
        println!("stored settings without assistant: {stored}");
        println!("loaded assistant settings: {:?}", loaded.assistant);
        assert!(loaded.enabled, "the stored fields still load");
        let assistant = loaded.assistant;
        assert_eq!(assistant, AssistantSettings::default());
        assert!(assistant.enabled);
        assert_eq!(
            (
                assistant.recheck_active_minutes,
                assistant.recheck_quiet_minutes
            ),
            (60, 240)
        );
        assert_eq!(assistant.extra_brief_times, ["13:00", "17:00"]);
        assert_eq!(
            (
                assistant.max_interrupts_per_day,
                assistant.max_wakes_per_day
            ),
            (4, 24)
        );
        assert!(assistant.validate().is_ok());

        let partial: AssistantSettings =
            serde_json::from_str(r#"{"maxWakesPerDay":10}"#).unwrap();
        assert_eq!(partial.max_wakes_per_day, 10);
        assert_eq!(partial.recheck_active_minutes, 60, "other fields default");
    }

    #[tokio::test]
    async fn invalid_brief_times_are_refused() {
        let pool = crate::storage::memory().await.expect("hub db");
        let with_times = |times: &[&str]| AssistantSettings {
            extra_brief_times: times.iter().map(|time| time.to_string()).collect(),
            ..AssistantSettings::default()
        };
        let refused: [&[&str]; 8] = [
            &["25:00"],
            &["13:60"],
            &["9:00"],
            &["13-00"],
            &["13:00 "],
            &[""],
            &["13:00", "13:00"],
            &["09:00", "13:00", "17:00"],
        ];
        for times in refused {
            let error = set_assistant(&pool, with_times(times))
                .await
                .expect_err("refused");
            assert!(
                error.to_string().starts_with("assistant settings: "),
                "{times:?}: {error}"
            );
        }
        assert_eq!(
            load(&pool).await.unwrap().assistant,
            AssistantSettings::default(),
            "a refused change writes nothing"
        );
        for invalid in [
            AssistantSettings {
                recheck_active_minutes: 0,
                ..AssistantSettings::default()
            },
            AssistantSettings {
                recheck_quiet_minutes: MAX_RECHECK_MINUTES + 1,
                ..AssistantSettings::default()
            },
            AssistantSettings {
                max_wakes_per_day: 0,
                ..AssistantSettings::default()
            },
            AssistantSettings {
                max_interrupts_per_day: 25,
                ..AssistantSettings::default()
            },
        ] {
            assert!(invalid.validate().is_err(), "{invalid:?}");
        }

        let saved = set_assistant(
            &pool,
            AssistantSettings {
                enabled: false,
                ..with_times(&["00:00", "23:59"])
            },
        )
        .await
        .unwrap();
        assert_eq!(load(&pool).await.unwrap(), saved);
        assert!(!saved.assistant.enabled);
        assert!(!saved.enabled, "the supervisor switch is untouched");
        let none = set_assistant(&pool, with_times(&[])).await.unwrap();
        assert!(none.assistant.extra_brief_times.is_empty());
    }
}
