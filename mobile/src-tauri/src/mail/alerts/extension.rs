//! The separate refresh credential of the iOS notification extension: one shared-Keychain item
//! listing only the accounts whose alerts are on, read by
//! `ios-templates/extensions/shared/MailAlert.swift`. It is rewritten from the watch list, so
//! turning alerts off, removing an account or resetting the store removes its entry. The alert
//! settings both phones' native alert code applies are published first ([`super::rules`]).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::watches::{Provider, Watch};
#[cfg(target_os = "ios")]
use super::Alerts;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionAccount {
    pub account_id: String,
    pub provider: Provider,
    /// The relay mailbox a signal names.
    pub handle: String,
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    /// Sender addresses the account blocked; the extension applies no other mail decision.
    pub blocked: Vec<String>,
}

/// `lookup` answers the relay handle, the client credential and the blocked senders of one
/// watched account.
#[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
pub fn extension_accounts(
    watches: &BTreeMap<String, Watch>,
    lookup: impl Fn(&str) -> Option<(String, String, String, String, Vec<String>)>,
) -> Vec<ExtensionAccount> {
    watches
        .iter()
        .filter(|(_, watch)| !watch.removing)
        .filter_map(|(account_id, watch)| {
            let (handle, client_id, client_secret, refresh_token, blocked) = lookup(account_id)?;
            Some(ExtensionAccount {
                account_id: account_id.clone(),
                provider: watch.provider,
                handle,
                client_id,
                client_secret,
                refresh_token,
                blocked,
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
        Some((
            handle,
            credential.client_id,
            credential.client_secret,
            credential.refresh_token,
            ferryx_mail::account::blocked_senders(&conn, account_id).ok()?,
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
                let blocked = vec!["b@x".to_string()];
                ("h".into(), "c".into(), String::new(), "r".into(), blocked)
            })
        });
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].account_id, "a");
        assert!(extension_accounts(&BTreeMap::new(), |_| None).is_empty());
    }
}
