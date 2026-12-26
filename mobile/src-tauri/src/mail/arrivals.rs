//! The local notification of each new message, shared by every path that finds mail: the
//! background sync behind a signal, the periodic job, and the iOS notification extension
//! (`ios-templates/extensions/shared/MailAlert.swift`), which computes the same key. A key that
//! was announced once is never announced again.

use std::collections::BTreeMap;

use ferryx_mail::alert_policy::{self, AlertRule};
#[cfg(target_os = "ios")]
use ferryx_mail::host::AccountRunStatus;
use ferryx_mail::host::{NewMailArrival, RunOnceReport};
use sha2::{Digest, Sha256};

/// Keys kept in the announced list; `MailAlert.ledgerLimit` in the extension.
#[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
const LEDGER_LIMIT: usize = 500;

/// The notification identifier of one message of one mailbox. `Message-ID` is compared without
/// its angle brackets, which not every source keeps.
pub fn notification_key(account_id: &str, message_id: &str) -> String {
    let message_id = message_id.trim();
    let message_id = message_id.strip_prefix('<').unwrap_or(message_id);
    let message_id = message_id.strip_suffix('>').unwrap_or(message_id);
    let digest = Sha256::new()
        .chain_update(account_id.as_bytes())
        .chain_update([0])
        .chain_update(message_id.as_bytes())
        .finalize();
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("mail-new:{hex}")
}

pub trait ArrivalSink {
    /// Shows the notification unless `key` was already announced, and records it. An empty
    /// `body` is a message without a subject, which the platform names in its own language.
    fn post_once(&self, key: &str, title: &str, body: &str) -> Result<(), String>;
}

/// Posts what the account's alert setting lets through.
pub fn announce(
    sink: &dyn ArrivalSink,
    account_id: &str,
    rule: AlertRule,
    new_mail: &str,
    arrivals: &[NewMailArrival],
) {
    for arrival in arrivals {
        let Some((title, body)) =
            rule.alert(new_mail, &arrival.category, &arrival.sender, &arrival.subject)
        else {
            continue;
        };
        let key = notification_key(account_id, &arrival.message_id);
        if let Err(error) = sink.post_once(&key, &title, &body) {
            eprintln!("a new mail notification was not shown: {error}");
        }
    }
}

/// The announced list with `key` added, or `None` when it already is in it.
#[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
pub(crate) fn announced(mut ledger: Vec<String>, key: &str) -> Option<Vec<String>> {
    if ledger.iter().any(|known| known == key) {
        return None;
    }
    ledger.push(key.to_string());
    let excess = ledger.len().saturating_sub(LEDGER_LIMIT);
    ledger.drain(..excess);
    Some(ledger)
}

/// The identifier of the Android alert that says mail arrived when the sync behind it failed.
/// One per account, so a repeat replaces it.
#[cfg_attr(not(any(target_os = "android", test)), allow(dead_code))]
pub fn fallback_id(account_id: &str) -> String {
    format!("mail-fallback:{account_id}")
}

/// The one iPhone notification of a fast-alert account. `id` is also the collapse ID of the
/// watched-mailbox push, so each alert replaces the one before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot {
    pub id: String,
    /// The relay mailbox the push names, while there is one.
    pub handle: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotAlert {
    pub title: String,
    pub body: String,
    /// New messages the slot stands for.
    pub count: usize,
    pub silent: bool,
}

#[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
pub trait SlotSink {
    /// The announced keys.
    fn announced(&self) -> Result<Vec<String>, String>;
    /// When the extension showed a watched-mailbox alert since the last pass, in Unix ms.
    fn watched_at(&self, handle: &str) -> Result<Option<i64>, String>;
    fn clear_watched(&self, handle: &str) -> Result<(), String>;
    /// The messages the slot's listed notification already stands for; 0 when none is listed.
    fn listed_count(&self, slot: &str) -> Result<usize, String>;
    fn post_slot(&self, slot: &str, alert: &SlotAlert) -> Result<(), String>;
    fn record(&self, keys: &[String]) -> Result<(), String>;
}

/// Puts the unannounced messages of one pass into the account's slot. It is silent only when the
/// extension already alerted and every message was first seen no later than that; otherwise it
/// sounds. `seen_at_ms` is when the pass had fetched them.
#[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
pub fn announce_slot(
    sink: &dyn SlotSink,
    account_id: &str,
    slot: &Slot,
    rule: AlertRule,
    new_mail: &str,
    arrivals: &[NewMailArrival],
    seen_at_ms: i64,
) -> Result<(), String> {
    let watched = match &slot.handle {
        Some(handle) => sink.watched_at(handle)?,
        None => None,
    };
    let announced = sink.announced()?;
    let mut keys: Vec<String> = Vec::new();
    let mut newest: Option<(u64, String, String)> = None;
    for arrival in arrivals {
        let Some((title, body)) =
            rule.alert(new_mail, &arrival.category, &arrival.sender, &arrival.subject)
        else {
            continue;
        };
        let key = notification_key(account_id, &arrival.message_id);
        if announced.contains(&key) || keys.contains(&key) {
            continue;
        }
        keys.push(key);
        if newest.as_ref().is_none_or(|(cursor, ..)| arrival.cursor >= *cursor) {
            newest = Some((arrival.cursor, title, body));
        }
    }
    if let Some((_, title, body)) = newest {
        let alert = SlotAlert {
            title,
            body,
            count: sink.listed_count(&slot.id)? + keys.len(),
            silent: watched.is_some_and(|at| seen_at_ms <= at),
        };
        // Recorded only once shown, so a failure alerts again.
        sink.post_slot(&slot.id, &alert)?;
        sink.record(&keys)?;
    }
    if let (Some(handle), Some(_)) = (&slot.handle, watched) {
        sink.clear_watched(handle)?;
    }
    Ok(())
}

/// Announces what a background pass stored. `slots` are the fast-alert accounts.
pub fn announce_report(report: &RunOnceReport, slots: &BTreeMap<String, Slot>, seen_at_ms: i64) {
    #[cfg(target_os = "ios")]
    let sink = super::arrivals_ios::Sink;
    #[cfg(target_os = "android")]
    let sink = super::arrivals_android::Sink;
    #[cfg(any(target_os = "ios", target_os = "android"))]
    for account in &report.accounts {
        let (rule, new_mail) = setting(&account.account_id);
        #[cfg(target_os = "ios")]
        if let Some(slot) = slots.get(&account.account_id) {
            // A failed account keeps the extension's record for the pass that reaches it.
            if account.status != AccountRunStatus::Failed || !account.arrivals.is_empty() {
                if let Err(error) = announce_slot(
                    &sink,
                    &account.account_id,
                    slot,
                    rule,
                    &new_mail,
                    &account.arrivals,
                    seen_at_ms,
                ) {
                    eprintln!("a new mail notification was not shown: {error}");
                }
            }
            continue;
        }
        announce(&sink, &account.account_id, rule, &new_mail, &account.arrivals);
        // The real messages replace the generic alert of an earlier failed sync.
        #[cfg(target_os = "android")]
        if !account.arrivals.is_empty() {
            if let Err(error) = super::arrivals_android::remove(&fallback_id(&account.account_id)) {
                eprintln!("the generic mail alert was not removed: {error}");
            }
        }
    }
    #[cfg(not(target_os = "ios"))]
    let _ = (slots, seen_at_ms);
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    let _ = report;
}

/// Hands the accounts' alert settings (`alerts/rules.rs`) to the native alert code.
#[cfg(any(target_os = "ios", target_os = "android"))]
pub(super) fn publish_rules(json: &str) -> Result<(), String> {
    #[cfg(target_os = "ios")]
    return super::arrivals_ios::publish_rules(json);
    #[cfg(target_os = "android")]
    return super::arrivals_android::publish_rules(json);
}

/// The account's alert setting. An unreadable one alerts as an account without a setting does.
#[cfg_attr(not(any(target_os = "ios", target_os = "android")), allow(dead_code))]
fn setting(account_id: &str) -> (AlertRule, String) {
    let read = || -> ferryx_mail::error::Result<(AlertRule, String)> {
        ferryx_mail::state::ctx()?.with_db(|conn| {
            Ok((
                alert_policy::rule(conn, account_id)?,
                alert_policy::new_mail_text(conn)?,
            ))
        })
    };
    read().unwrap_or_else(|error| {
        eprintln!("the alert setting was not read: {error}");
        (AlertRule::default(), "New mail".to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Fake(Mutex<Vec<(String, String)>>);

    impl ArrivalSink for Fake {
        fn post_once(&self, key: &str, _: &str, body: &str) -> Result<(), String> {
            let mut posted = self.0.lock().expect("lock");
            if !posted.iter().any(|(known, _)| known == key) {
                posted.push((key.into(), body.into()));
            }
            Ok(())
        }
    }

    fn arrival(message_id: &str, subject: &str) -> NewMailArrival {
        NewMailArrival {
            email_id: "e".into(),
            message_id: message_id.into(),
            sender: "Sender".into(),
            subject: subject.into(),
            category: "personal".into(),
            cursor: 1,
            epoch: 1,
        }
    }

    #[test]
    fn one_message_is_announced_once_per_account() {
        let sink = Fake::default();
        let rule = AlertRule::default();
        announce(&sink, "a", rule, "New mail", &[arrival("<1@x>", "Hi")]);
        announce(&sink, "a", rule, "New mail", &[arrival("1@x", "Hi")]);
        announce(&sink, "b", rule, "New mail", &[arrival("<1@x>", "")]);
        let posted = sink.0.lock().expect("lock");
        assert_eq!(posted.len(), 2);
        assert_eq!(posted[1].1, "");
    }

    #[test]
    fn people_only_posts_a_person_and_not_a_newsletter() {
        let sink = Fake::default();
        let rule = AlertRule {
            mode: ferryx_mail::alert_policy::AlertMode::People,
            ..AlertRule::default()
        };
        let newsletter = NewMailArrival {
            category: "newsletter".into(),
            ..arrival("<n@x>", "Digest")
        };
        announce(&sink, "a", rule, "New mail", &[newsletter, arrival("<p@x>", "Lunch")]);
        let posted = sink.0.lock().expect("lock");
        assert_eq!(posted.len(), 1);
        assert_eq!(posted[0].1, "Lunch");
    }

    #[derive(Default)]
    struct Slots {
        ledger: Mutex<Vec<String>>,
        watched: Mutex<Option<i64>>,
        /// The one listed notification of each slot.
        listed: Mutex<BTreeMap<String, SlotAlert>>,
    }

    impl SlotSink for Slots {
        fn announced(&self) -> Result<Vec<String>, String> {
            Ok(self.ledger.lock().expect("lock").clone())
        }
        fn watched_at(&self, _: &str) -> Result<Option<i64>, String> {
            Ok(*self.watched.lock().expect("lock"))
        }
        fn clear_watched(&self, _: &str) -> Result<(), String> {
            *self.watched.lock().expect("lock") = None;
            Ok(())
        }
        fn listed_count(&self, slot: &str) -> Result<usize, String> {
            Ok(self.listed.lock().expect("lock").get(slot).map_or(0, |a| a.count))
        }
        fn post_slot(&self, slot: &str, alert: &SlotAlert) -> Result<(), String> {
            self.listed.lock().expect("lock").insert(slot.into(), alert.clone());
            Ok(())
        }
        fn record(&self, keys: &[String]) -> Result<(), String> {
            self.ledger.lock().expect("lock").extend_from_slice(keys);
            Ok(())
        }
    }

    fn pass(sink: &Slots, account: &str, arrivals: &[NewMailArrival], seen_at: i64) {
        let slot = Slot {
            id: format!("slot-{account}"),
            handle: Some("h".into()),
        };
        announce_slot(sink, account, &slot, AlertRule::default(), "New mail", arrivals, seen_at)
            .expect("announced");
    }

    fn listed(sink: &Slots, account: &str) -> SlotAlert {
        sink.listed.lock().expect("lock")[&format!("slot-{account}")].clone()
    }

    #[test]
    fn one_slot_per_account_holds_the_newest_message_and_the_count() {
        let sink = Slots::default();
        // Sync before the signal: it sounds.
        pass(&sink, "a", &[arrival("<1@x>", "One")], 10);
        assert!(!listed(&sink, "a").silent);
        // A later message replaces it instead of adding a second.
        let newer = NewMailArrival {
            cursor: 2,
            ..arrival("<2@x>", "Two")
        };
        pass(&sink, "a", &[newer], 20);
        assert_eq!((listed(&sink, "a").body.as_str(), listed(&sink, "a").count), ("Two", 2));
        // A repeated signal finds nothing new and posts nothing.
        pass(&sink, "a", &[arrival("<1@x>", "One")], 30);
        assert_eq!(listed(&sink, "a").body, "Two");
        // Two fast accounts have a slot each.
        pass(&sink, "b", &[arrival("<1@x>", "Other")], 30);
        assert_eq!(sink.listed.lock().expect("lock").len(), 2);
    }

    #[test]
    fn a_slot_is_silent_only_for_mail_seen_before_the_extensions_alert() {
        let sink = Slots::default();
        *sink.watched.lock().expect("lock") = Some(100);
        pass(&sink, "a", &[arrival("<1@x>", "One")], 90);
        assert!(listed(&sink, "a").silent);
        assert_eq!(*sink.watched.lock().expect("lock"), None);
        // A late signal: the mail was first seen after the alert, so it is unsure and sounds.
        *sink.watched.lock().expect("lock") = Some(100);
        pass(&sink, "a", &[arrival("<2@x>", "Two")], 200);
        assert!(!listed(&sink, "a").silent);
    }

    #[test]
    fn the_announced_list_refuses_repeats_and_stays_bounded() {
        assert_eq!(announced(vec!["a".into()], "a"), None);
        let full: Vec<String> = (0..LEDGER_LIMIT).map(|n| n.to_string()).collect();
        let next = announced(full, "new").expect("added");
        assert_eq!(next.len(), LEDGER_LIMIT);
        assert_eq!((next[0].as_str(), next[LEDGER_LIMIT - 1].as_str()), ("1", "new"));
    }

    /// The Swift extension pins the same value in `mail_alert_test.swift`.
    #[test]
    fn the_key_matches_the_extension() {
        assert_eq!(
            notification_key("a", "<1@x>"),
            "mail-new:0b5af033c02a935cc0f5e6904245d1cc78657039374e69430bd4fff220a99770"
        );
    }
}
