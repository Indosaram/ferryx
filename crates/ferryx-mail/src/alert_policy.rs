//! What a new-mail alert of one account shows, and whether there is one at all. The setting lives
//! in the store's `app_settings`, beside the time of the account's last successful check.

use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::decision_sync::journal::{self, Stamp};
use crate::error::{MailFfiError, Result};

/// The Smart Inbox categories (`heuristic_classify`) that are not mail from a person. Every other
/// value, including none, alerts normally.
const BULK_CATEGORIES: [&str; 3] = ["newsletter", "promotion", "notification"];
pub(crate) const RULE_KEY: &str = "mail.alert_rule.";
const CHECKED_KEY: &str = "mail.last_checked.";
const TEXT_KEY: &str = "mail.alert_text";
const COMPUTER_KEY: &str = "mail.alert_computer.";

/// The paired computer the user chose to watch an account, kept while its alerts are off so
/// turning them on can choose it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertComputer {
    pub key: String,
    pub label: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlertMode {
    Off,
    #[default]
    All,
    People,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertPreview {
    #[default]
    SenderSubject,
    SenderOnly,
    /// "New mail", without sender or subject.
    Generic,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertRule {
    pub mode: AlertMode,
    pub preview: AlertPreview,
}

impl AlertRule {
    /// The title and body of the alert of one message; `None` for no alert. An empty body is a
    /// message without a subject. `new_mail` is the localized "New mail".
    pub fn alert(
        &self,
        new_mail: &str,
        category: &str,
        sender: &str,
        subject: &str,
    ) -> Option<(String, String)> {
        match self.mode {
            AlertMode::Off => return None,
            AlertMode::People if BULK_CATEGORIES.contains(&category) => return None,
            AlertMode::All | AlertMode::People => {}
        }
        Some(match self.preview {
            AlertPreview::SenderSubject => (sender.to_string(), subject.trim().to_string()),
            AlertPreview::SenderOnly => (sender.to_string(), new_mail.to_string()),
            AlertPreview::Generic => ("Ferryx".to_string(), new_mail.to_string()),
        })
    }
}

fn read(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()?)
}

fn write(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO app_settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = datetime('now')",
        params![key, value],
    )?;
    Ok(())
}

/// The account's setting; the default when none was saved.
pub fn rule(conn: &Connection, account_id: &str) -> Result<AlertRule> {
    match read(conn, &format!("{RULE_KEY}{account_id}"))? {
        Some(json) => serde_json::from_str(&json)
            .map_err(|error| MailFfiError::Internal(format!("alert setting: {error}"))),
        None => Ok(AlertRule::default()),
    }
}

pub fn set_rule(conn: &Connection, account_id: &str, rule: AlertRule) -> Result<()> {
    store_rule(conn, account_id, rule)?;
    journal::alert(conn, account_id, Stamp::Now)
}

/// [`set_rule`] without recording it for sync: for a rule that came from another device.
pub(crate) fn store_rule(conn: &Connection, account_id: &str, rule: AlertRule) -> Result<()> {
    let json = serde_json::to_string(&rule)
        .map_err(|error| MailFfiError::Internal(format!("alert setting: {error}")))?;
    write(conn, &format!("{RULE_KEY}{account_id}"), &json)
}

pub fn computer(conn: &Connection, account_id: &str) -> Result<Option<AlertComputer>> {
    Ok(read(conn, &format!("{COMPUTER_KEY}{account_id}"))?
        .and_then(|json| serde_json::from_str(&json).ok()))
}

pub fn set_computer(
    conn: &Connection,
    account_id: &str,
    computer: Option<&AlertComputer>,
) -> Result<()> {
    let key = format!("{COMPUTER_KEY}{account_id}");
    let Some(computer) = computer else {
        conn.execute("DELETE FROM app_settings WHERE key = ?1", params![key])?;
        return Ok(());
    };
    let json = serde_json::to_string(computer)
        .map_err(|error| MailFfiError::Internal(format!("alert computer: {error}")))?;
    write(conn, &key, &json)
}

/// "New mail" in the language of the screen that last saved a setting.
pub fn new_mail_text(conn: &Connection) -> Result<String> {
    Ok(read(conn, TEXT_KEY)?.unwrap_or_else(|| "New mail".to_string()))
}

pub fn set_new_mail_text(conn: &Connection, text: &str) -> Result<()> {
    write(conn, TEXT_KEY, text)
}

/// Unix seconds of the account's last sync pass that reached the server.
pub fn last_checked(conn: &Connection, account_id: &str) -> Result<Option<u64>> {
    Ok(read(conn, &format!("{CHECKED_KEY}{account_id}"))?.and_then(|value| value.parse().ok()))
}

pub(crate) fn record_checked(conn: &Connection, account_id: &str) -> Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    write(conn, &format!("{CHECKED_KEY}{account_id}"), &now.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi::organize_api::heuristic_classify;

    fn alert(mode: AlertMode, from: &str, subject: &str) -> Option<(String, String)> {
        let rule = AlertRule {
            mode,
            preview: AlertPreview::SenderSubject,
        };
        rule.alert("New mail", heuristic_classify(from, subject), from, subject)
    }

    #[test]
    fn people_only_suppresses_a_newsletter_and_alerts_for_a_person() {
        let newsletter = ("newsletter@shop.example", "Weekly digest");
        assert_eq!(alert(AlertMode::People, newsletter.0, newsletter.1), None);
        assert!(alert(AlertMode::All, newsletter.0, newsletter.1).is_some());
        assert!(alert(AlertMode::People, "kim@example.com", "Lunch?").is_some());
        assert_eq!(alert(AlertMode::Off, "kim@example.com", "Lunch?"), None);
    }

    /// `MailAlert.category` in the iOS extension pins the same list in `mail_alert_test.swift`.
    #[test]
    fn the_classes_the_extension_repeats() {
        for (from, subject, category) in [
            ("noreply@x.example", "Hi", "notification"),
            ("a@x.example", "Security alert", "notification"),
            ("newsletter@shop.example", "Hi", "newsletter"),
            ("a@x.example", "Weekly Digest", "newsletter"),
            ("deals@shop.example", "Hi", "promotion"),
            ("a@x.example", "50% off today", "promotion"),
            ("kim@example.com", "Lunch?", "personal"),
        ] {
            assert_eq!(heuristic_classify(from, subject), category, "{from} {subject}");
        }
    }

    #[test]
    fn an_unclassified_message_alerts_normally() {
        let rule = AlertRule {
            mode: AlertMode::People,
            preview: AlertPreview::SenderSubject,
        };
        for category in ["", "something-new"] {
            assert!(rule.alert("New mail", category, "a", "b").is_some());
        }
    }

    #[test]
    fn the_preview_leaves_out_what_it_hides() {
        let shown = |preview| {
            AlertRule {
                mode: AlertMode::All,
                preview,
            }
            .alert("새 메일", "personal", "Kim", " Lunch ")
            .expect("alert")
        };
        assert_eq!(shown(AlertPreview::SenderSubject), ("Kim".into(), "Lunch".into()));
        assert_eq!(shown(AlertPreview::SenderOnly), ("Kim".into(), "새 메일".into()));
        assert_eq!(shown(AlertPreview::Generic), ("Ferryx".into(), "새 메일".into()));
    }

    #[test]
    fn settings_round_trip_through_the_store() {
        let conn = Connection::open_in_memory().expect("database");
        ferryx_mail_core::db::migrations::run_migrations(&conn).expect("schema");
        assert_eq!(rule(&conn, "a").expect("default"), AlertRule::default());
        let off = AlertRule {
            mode: AlertMode::Off,
            preview: AlertPreview::Generic,
        };
        set_rule(&conn, "a", off).expect("saved");
        assert_eq!(rule(&conn, "a").expect("read"), off);
        assert_eq!(rule(&conn, "b").expect("other"), AlertRule::default());
        assert_eq!(last_checked(&conn, "a").expect("never"), None);
        record_checked(&conn, "a").expect("recorded");
        assert!(last_checked(&conn, "a").expect("read").is_some());
        assert_eq!(new_mail_text(&conn).expect("default"), "New mail");
        set_new_mail_text(&conn, "새 메일").expect("saved");
        assert_eq!(new_mail_text(&conn).expect("read"), "새 메일");
        let chosen = AlertComputer {
            key: "paired:m".into(),
            label: "Studio".into(),
        };
        set_computer(&conn, "a", Some(&chosen)).expect("saved");
        assert_eq!(computer(&conn, "a").expect("read"), Some(chosen));
        set_computer(&conn, "a", None).expect("forgotten");
        assert_eq!(computer(&conn, "a").expect("read"), None);
    }
}
