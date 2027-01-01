//! The separate refresh credential of the iOS notification extension: one shared-Keychain item
//! listing only the accounts whose alerts are on, read by
//! `ios-templates/extensions/shared/MailAlert.swift`. It is rewritten from the watch list, so
//! turning alerts off, removing an account or resetting the store removes its entry. The alert
//! settings both phones' native alert code applies are published first ([`super::rules`]).

use std::collections::BTreeMap;

use ferryx_mail::ffi::organize_api::AlertFilterRule;
use serde::{Deserialize, Serialize};

use super::watches::{Provider, Watch};
#[cfg(target_os = "ios")]
use super::Alerts;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionAccount {
    pub account_id: String,
    pub provider: Provider,
    /// The relay mailbox a signal names.
    pub handle: String,
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    #[serde(flatten)]
    pub decisions: Decisions,
}

impl std::fmt::Debug for ExtensionAccount {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExtensionAccount")
            .field("account_id", &self.account_id)
            .field("provider", &self.provider)
            .finish_non_exhaustive()
    }
}

/// The mail decisions the extension applies itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decisions {
    /// Sender addresses the account blocked.
    pub blocked: Vec<String>,
    /// [`notification_key`] of every known message of a muted thread.
    pub muted: Vec<String>,
    pub rules: Vec<AlertFilterRule>,
}

/// `lookup` answers the relay handle, the client credential and the mail decisions of one
/// watched account.
#[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
pub fn extension_accounts(
    watches: &BTreeMap<String, Watch>,
    lookup: impl Fn(&str) -> Option<(String, String, String, String, Decisions)>,
) -> Vec<ExtensionAccount> {
    watches
        .iter()
        .filter(|(_, watch)| !watch.removing)
        .filter_map(|(account_id, watch)| {
            let (handle, client_id, client_secret, refresh_token, decisions) = lookup(account_id)?;
            Some(ExtensionAccount {
                account_id: account_id.clone(),
                provider: watch.provider,
                handle,
                client_id,
                client_secret,
                refresh_token,
                decisions,
            })
        })
        .collect()
}

#[cfg(target_os = "ios")]
pub(super) fn publish(alerts: &Alerts) {
    use crate::mail::keystore::ios::replace_shared_item;

    let Ok(watches) = alerts.watches() else {
        return;
    };
    let ctx = ferryx_mail::state::ctx().ok();
    let accounts = extension_accounts(&watches, |account_id| {
        let ctx = ctx.as_ref()?;
        let handle = alerts.mailbox(account_id).ok()??.handle?;
        let conn = ctx.pool.get().ok()?;
        let credential =
            ferryx_mail::account::refresh_credential(&conn, &ctx.credential_key, account_id)
                .ok()??;
        // Decisions that cannot be read drop the account: its alerts stay generic.
        let decisions = Decisions {
            blocked: ferryx_mail::account::blocked_senders(&conn, account_id).ok()?,
            muted: ferryx_mail::sync::muted_message_ids(&conn, account_id)
                .ok()?
                .iter()
                .map(|id| crate::mail::arrivals::notification_key(account_id, id))
                .collect(),
            rules: ferryx_mail::ffi::organize_api::alert_filter_rules(&conn, account_id).ok()?,
        };
        Some((
            handle,
            credential.client_id,
            credential.client_secret,
            credential.refresh_token,
            decisions,
        ))
    });
    let secret = (!accounts.is_empty())
        .then(|| serde_json::to_vec(&accounts).ok())
        .flatten();
    if let Err(error) = replace_shared_item(
        "com.ferryx.mobile.mail.alerts",
        "accounts",
        secret.as_deref(),
    ) {
        eprintln!("the notification extension credential was not saved: {error:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch() -> Watch {
        Watch {
            provider: Provider::Outlook,
            handle: None,
            subscription_id: None,
            expires_at: None,
            watched_at: 0,
            needs_app: false,
            held_elsewhere: false,
            removing: false,
            sole: false,
        }
    }

    #[test]
    fn only_watched_accounts_with_a_credential_are_shared() {
        let watches = BTreeMap::from([("a".to_string(), watch()), ("b".to_string(), watch())]);
        let shared = extension_accounts(&watches, |id| {
            (id == "a").then(|| {
                let decisions = Decisions {
                    muted: vec!["mail-new:00".to_string()],
                    ..Decisions::default()
                };
                ("h".into(), "c".into(), String::new(), "r".into(), decisions)
            })
        });
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].account_id, "a");
        let json = serde_json::to_value(&shared[0]).expect("json");
        assert_eq!(json["muted"], serde_json::json!(["mail-new:00"]));
        assert_eq!(json["rules"], serde_json::json!([]));
        assert!(extension_accounts(&BTreeMap::new(), |_| None).is_empty());
    }
}
