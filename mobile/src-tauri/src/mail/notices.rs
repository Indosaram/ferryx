//! OS-local notifications of the phone's mail: the due prompt of a `confirm` scheduled send, and
//! one "not sent yet" notice when the app leaves with a user's mail still queued. Nothing here
//! sends mail. The texts come from the webview, which owns the locale catalog.
#![cfg_attr(not(any(target_os = "ios", target_os = "android")), allow(dead_code))]

use std::sync::{Arc, Mutex, PoisonError};

use ferryx_mail::host;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::State;

use super::commands::{blocking, MailCommandError, MailHost};

/// Notification identifiers of scheduled sends; the rest of the identifier is the row id.
const SCHEDULED_PREFIX: &str = "mail-scheduled:";
#[cfg_attr(not(any(target_os = "ios", target_os = "android")), allow(dead_code))]
pub(super) const OUTBOX_ID: &str = "mail-outbox-unsent";
/// A queued send due this soon will not go out before the app is suspended.
const DUE_SOON_MS: i64 = 60_000;

/// One pending `confirm` send as the webview lists it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledNotice {
    pub id: String,
    pub due_at_ms: i64,
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct NoticeSync {
    /// False when the OS does not let the app post notifications.
    pub permission: bool,
}

/// Whether `identifier` is a due scheduled send. iOS shows that one even in front: the in-app
/// prompt exists only while the mail view is open.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
pub(crate) fn is_due_notice(identifier: &str) -> bool {
    identifier.starts_with(SCHEDULED_PREFIX)
}

/// The tap link of a scheduled send, accepted by `apns::validate_tap_url`.
pub(super) fn tap_link(id: &str) -> String {
    format!("/?panel=mail&scheduled={id}")
}

pub(super) trait NoticePlatform {
    /// Asks on first use.
    fn permission(&self) -> Result<bool, String>;
    /// Identifiers this app has armed or still shows.
    fn known(&self) -> Result<Vec<String>, String>;
    /// Posts `notice` at its due time under `identifier`, replacing what that identifier had.
    fn arm(&self, identifier: &str, notice: &ScheduledNotice) -> Result<(), String>;
    /// Cancels and withdraws `identifier`.
    fn remove(&self, identifier: &str) -> Result<(), String>;
}

/// Makes the OS notifications match `wanted`: a new time replaces the old one, a row that is gone
/// loses its notification, and an overdue row keeps the one already shown without a second alert.
pub(super) fn apply(
    platform: &dyn NoticePlatform,
    wanted: &[ScheduledNotice],
    now_ms: i64,
) -> Result<NoticeSync, String> {
    let identifiers: Vec<String> = wanted
        .iter()
        .map(|notice| format!("{SCHEDULED_PREFIX}{}", notice.id))
        .collect();
    for known in platform.known()? {
        if known.starts_with(SCHEDULED_PREFIX) && !identifiers.contains(&known) {
            platform.remove(&known)?;
        }
    }
    if wanted.is_empty() {
        return Ok(NoticeSync { permission: true });
    }
    let permission = platform.permission()?;
    for (identifier, notice) in identifiers.iter().zip(wanted) {
        if notice.due_at_ms <= now_ms {
            continue;
        }
        match platform.arm(identifier, notice) {
            Ok(()) => {}
            // The OS refuses a request it may not show; the app shows overdue items instead.
            Err(error) if !permission => eprintln!("a mail notice was not armed: {error}"),
            Err(error) => return Err(error),
        }
    }
    Ok(NoticeSync { permission })
}

/// Whether mail the user sent is still waiting: a queued outbox item, a scheduled row whose
/// attempt failed, or an undo-window row that is due and not gone.
pub(super) fn has_unsent(outbox: &Value, scheduled: &Value, now_ms: i64) -> bool {
    let rows = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let status = |row: &Value| row["status"].as_str().unwrap_or_default().to_string();
    rows(outbox)
        .iter()
        .any(|row| matches!(status(row).as_str(), "queued" | "failed" | "sending"))
        || rows(scheduled).iter().any(|row| {
            let due = row["scheduled_at"]
                .as_str()
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                .is_some_and(|at| at.timestamp_millis() <= now_ms + DUE_SOON_MS);
            matches!(status(row).as_str(), "pending" | "sending")
                && (row["retry_count"].as_i64().unwrap_or(0) > 0 || (row["mode"] == "auto" && due))
        })
}

/// Posts the notice that a mail watch waits for the user. Blocking.
pub(crate) fn post_attention() -> Result<(), String> {
    #[cfg(any(target_os = "ios", target_os = "android"))]
    platform()?.show_attention()?;
    Ok(())
}

static OUTBOX_TEXT: Mutex<Option<(String, String)>> = Mutex::new(None);
/// One reconciliation at a time, so an older list cannot finish after a newer one.
static SYNC: Mutex<()> = Mutex::new(());

#[cfg(target_os = "ios")]
fn platform() -> Result<super::notices_ios::Notices, String> {
    Ok(super::notices_ios::Notices)
}

#[cfg(target_os = "android")]
fn platform() -> Result<super::notices_android::Notices, String> {
    Ok(super::notices_android::Notices)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn failed(error: String) -> MailCommandError {
    MailCommandError::new("MAIL_NOTICE_UNAVAILABLE", error)
}

#[tauri::command]
pub async fn cmd_mail_notice_sync(
    mail: State<'_, Arc<MailHost>>,
    launch: String,
    notices: Vec<ScheduledNotice>,
) -> Result<NoticeSync, MailCommandError> {
    mail.authorize(&launch)?;
    blocking(move || {
        let _one = SYNC.lock().unwrap_or_else(PoisonError::into_inner);
        #[cfg(any(target_os = "ios", target_os = "android"))]
        return apply(&platform().map_err(failed)?, &notices, now_ms()).map_err(failed);
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        {
            let _ = notices;
            Err(failed("only iOS and Android post mail notices".to_string()))
        }
    })
    .await
}

/// The text of the "not sent yet" notice, in the user's language.
#[tauri::command]
pub fn cmd_mail_notice_outbox_text(
    mail: State<'_, Arc<MailHost>>,
    launch: String,
    title: String,
    body: String,
) -> Result<(), MailCommandError> {
    mail.authorize(&launch)?;
    *OUTBOX_TEXT.lock().unwrap_or_else(PoisonError::into_inner) = Some((title, body));
    Ok(())
}

fn list(method: &str) -> Result<Value, String> {
    tauri::async_runtime::block_on(ferryx_mail::dispatch::dispatch(method, json!([""])))
        .map_err(|error| error.to_string())
}

/// The app is in the background and its workers have stopped.
pub(super) async fn backgrounded() {
    let text = OUTBOX_TEXT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let Some((title, body)) = text else { return };
    let posted = tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        if !host::is_open()
            || !has_unsent(&list("ListOutbox")?, &list("ListScheduledSends")?, now_ms())
        {
            return Ok(());
        }
        #[cfg(any(target_os = "ios", target_os = "android"))]
        platform()?.show_outbox(&title, &body)?;
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        let _ = (title, body);
        Ok(())
    })
    .await;
    match posted {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("the unsent mail notice was not posted: {error}"),
        Err(error) => eprintln!("the unsent mail notice task failed: {error}"),
    }
}

/// The app is in front again: the "not sent yet" notice has served its purpose.
pub(super) fn foregrounded() {
    #[cfg(any(target_os = "ios", target_os = "android"))]
    tauri::async_runtime::spawn_blocking(|| {
        if let Err(error) = platform().and_then(|platform| platform.remove(OUTBOX_ID)) {
            eprintln!("the unsent mail notice was not removed: {error}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    #[test]
    fn only_a_due_scheduled_send_is_shown_while_the_app_is_in_front() {
        assert!(is_due_notice("mail-scheduled:row-1"));
        assert!(!is_due_notice(OUTBOX_ID));
        assert!(!is_due_notice("relay-attention"));
    }

    #[derive(Default)]
    struct Fake {
        shown: RefCell<BTreeMap<String, i64>>,
        arms: RefCell<usize>,
        denied: bool,
    }

    impl NoticePlatform for Fake {
        fn permission(&self) -> Result<bool, String> {
            Ok(!self.denied)
        }
        fn known(&self) -> Result<Vec<String>, String> {
            Ok(self.shown.borrow().keys().cloned().collect())
        }
        fn arm(&self, identifier: &str, notice: &ScheduledNotice) -> Result<(), String> {
            if self.denied {
                return Err("denied".into());
            }
            *self.arms.borrow_mut() += 1;
            self.shown
                .borrow_mut()
                .insert(identifier.to_string(), notice.due_at_ms);
            Ok(())
        }
        fn remove(&self, identifier: &str) -> Result<(), String> {
            self.shown.borrow_mut().remove(identifier);
            Ok(())
        }
    }

    fn notice(id: &str, due_at_ms: i64) -> ScheduledNotice {
        ScheduledNotice {
            id: id.into(),
            due_at_ms,
            title: "t".into(),
            body: "b".into(),
        }
    }

    #[test]
    fn rescheduling_replaces_and_cancelling_removes_the_notification() {
        let fake = Fake::default();
        fake.shown.borrow_mut().insert("agent-push".into(), 0);
        apply(&fake, &[notice("a", 100), notice("b", 200)], 0).unwrap();
        apply(&fake, &[notice("a", 500)], 0).unwrap();
        assert_eq!(
            fake.shown.borrow().clone(),
            BTreeMap::from([
                ("agent-push".to_string(), 0),
                ("mail-scheduled:a".to_string(), 500)
            ])
        );
        apply(&fake, &[], 0).unwrap();
        assert_eq!(fake.known().unwrap(), ["agent-push"]);
    }

    #[test]
    fn an_overdue_row_is_not_alerted_again() {
        let fake = Fake::default();
        apply(&fake, &[notice("a", 100)], 0).unwrap();
        apply(&fake, &[notice("a", 100)], 100).unwrap();
        assert_eq!(*fake.arms.borrow(), 1);
        assert_eq!(fake.known().unwrap(), ["mail-scheduled:a"]);
    }

    #[test]
    fn a_denied_permission_is_reported_instead_of_failing() {
        let fake = Fake {
            denied: true,
            ..Fake::default()
        };
        assert_eq!(
            apply(&fake, &[notice("a", 100)], 0),
            Ok(NoticeSync { permission: false })
        );
    }

    #[test]
    fn the_tap_link_of_a_scheduled_send_is_an_accepted_link() {
        let link = tap_link("0b0e6b3e-1111-4222-8333-abcdefabcdef");
        assert_eq!(crate::apns::validate_tap_url(&link), Some(link.clone()));
    }

    #[test]
    fn only_mail_that_is_really_waiting_counts_as_unsent() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-09-05T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        let row = |mode: &str, status: &str, at: &str, retries: i64| json!([{ "mode": mode, "status": status, "scheduled_at": at, "retry_count": retries }]);
        let none = json!([]);
        let later = "2026-09-06T12:00:00Z";
        assert!(has_unsent(&json!([{ "status": "queued" }]), &none, now));
        assert!(!has_unsent(&json!([{ "status": "uncertain" }]), &none, now));
        assert!(has_unsent(
            &none,
            &row("auto", "pending", "2026-09-05T12:00:10Z", 0),
            now
        ));
        assert!(has_unsent(&none, &row("auto", "pending", later, 2), now));
        assert!(!has_unsent(&none, &row("auto", "pending", later, 0), now));
        assert!(!has_unsent(
            &none,
            &row("confirm", "pending", "2026-09-05T11:00:00Z", 0),
            now
        ));
        assert!(!has_unsent(&none, &row("auto", "uncertain", later, 1), now));
    }
}
