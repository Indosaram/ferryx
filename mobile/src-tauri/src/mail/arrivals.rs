//! The local notification of each new message, shared by every path that finds mail: the
//! background sync behind a signal, the periodic job, and the iOS notification extension
//! (`ios-templates/extensions/shared/MailAlert.swift`), which computes the same key. A key that
//! was announced once is never announced again.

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

pub fn announce(sink: &dyn ArrivalSink, account_id: &str, arrivals: &[NewMailArrival]) {
    for arrival in arrivals {
        let key = notification_key(account_id, &arrival.message_id);
        if let Err(error) = sink.post_once(&key, &arrival.sender, arrival.subject.trim()) {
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

/// Announces what a background pass stored.
pub fn announce_report(report: &RunOnceReport) {
    #[cfg(target_os = "ios")]
    let sink = super::arrivals_ios::Sink;
    #[cfg(target_os = "android")]
    let sink = super::arrivals_android::Sink;
    #[cfg(any(target_os = "ios", target_os = "android"))]
    for account in &report.accounts {
        announce(&sink, &account.account_id, &account.arrivals);
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    let _ = report;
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
            cursor: 1,
            epoch: 1,
        }
    }

    #[test]
    fn one_message_is_announced_once_per_account() {
        let sink = Fake::default();
        announce(&sink, "a", &[arrival("<1@x>", "Hi")]);
        announce(&sink, "a", &[arrival("1@x", "Hi")]);
        announce(&sink, "b", &[arrival("<1@x>", "")]);
        let posted = sink.0.lock().expect("lock");
        assert_eq!(posted.len(), 2);
        assert_eq!(posted[1].1, "");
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
