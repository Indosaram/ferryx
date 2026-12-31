//! Android delivery: the periodic sync job that runs while a mail account exists, and whether
//! FCM downgraded a mail signal (`MailPolicy.kt`), which makes every alert account best effort.

use std::sync::Arc;

use serde::Serialize;

use super::alerts::{Alerts, Relay};
use super::commands::{blocking, MailAccess, MailCommandError, MailHost};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct AlertDelivery {
    pub best_effort: bool,
    /// The Gmail, Outlook and fast-alert accounts it applies to.
    pub account_ids: Vec<String>,
    /// Accounts that are best effort whatever FCM did: another phone holds the Outlook
    /// subscription, or the watching computer is lost.
    pub late_account_ids: Vec<String>,
}

pub(super) fn downgraded() -> Result<bool, String> {
    #[cfg(target_os = "android")]
    return crate::push::android::with_app_class(
        "com.ferryx.mobile.MailPeriodicWork",
        |env, class, context| {
            env.call_static_method(
                class,
                "downgraded",
                "(Landroid/content/Context;)Z",
                &[jni::objects::JValue::Object(context)],
            )?
            .z()
        },
    )
    .map(|value| value.unwrap_or(false));
    #[cfg(not(target_os = "android"))]
    Ok(false)
}

/// Schedules the periodic job while an account exists and cancels it otherwise. Blocking.
pub(crate) fn reconcile_periodic(mail: &MailHost) {
    #[cfg(target_os = "android")]
    {
        let outcome = has_account(mail).and_then(|has_account| {
            crate::push::android::with_app_class(
                "com.ferryx.mobile.MailPeriodicWork",
                |env, class, context| {
                    env.call_static_method(
                        class,
                        "reconcile",
                        "(Landroid/content/Context;Z)V",
                        &[
                            jni::objects::JValue::Object(context),
                            jni::objects::JValue::Bool(has_account.into()),
                        ],
                    )?
                    .v()
                },
            )
        });
        if let Err(error) = outcome {
            eprintln!("the periodic mail sync was not scheduled: {error}");
        }
    }
    #[cfg(not(target_os = "android"))]
    let _ = mail;
}

#[cfg(target_os = "android")]
fn has_account(mail: &MailHost) -> Result<bool, String> {
    if !mail.configured().map_err(|error| error.code)? {
        return Ok(false);
    }
    mail.ensure_open().map_err(|error| error.code)?;
    let ctx = ferryx_mail::state::ctx().map_err(|error| error.to_string())?;
    let accounts = ferryx_mail::read::list_accounts(&ctx).map_err(|error| error.to_string())?;
    Ok(!accounts.is_empty())
}

impl MailAccess {
    pub async fn alerts_delivery(&self) -> Result<AlertDelivery, MailCommandError> {
        let host = Arc::clone(self.host());
        blocking(move || {
            let failed = |message: String| MailCommandError::new("MAIL_ALERTS_DELIVERY", message);
            let platform = host.platform()?;
            let alerts = Alerts::new(platform.as_ref(), Relay::from_build());
            let mut watches = alerts.watches().map_err(|error| failed(error.code()))?;
            watches.retain(|_, watch| !watch.removing);
            let hosts = alerts.hosts().map_err(|error| failed(error.code()))?;
            let mut late_account_ids: Vec<String> = watches
                .iter()
                .filter(|(_, watch)| watch.held_elsewhere)
                .map(|(id, _)| id.clone())
                .chain(
                    hosts
                        .iter()
                        .filter(|h| h.late)
                        .map(|h| h.account_id.clone()),
                )
                .collect();
            late_account_ids.sort();
            late_account_ids.dedup();
            let mut account_ids: Vec<String> = watches.into_keys().collect();
            account_ids.extend(hosts.into_iter().map(|host| host.account_id));
            account_ids.extend(
                alerts
                    .fast_accounts()
                    .map_err(|error| failed(error.code()))?,
            );
            account_ids.sort();
            account_ids.dedup();
            Ok(AlertDelivery {
                best_effort: downgraded().map_err(failed)?,
                account_ids,
                late_account_ids,
            })
        })
        .await
    }
}
