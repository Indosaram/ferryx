//! The phone's mail store, its notifications and its push alerts.

use std::future::Future;
use std::sync::Arc;

use ferryx_mail::alert_policy::{AlertComputer, AlertMode, AlertPreview};

use super::EventQueue;
use crate::mail::alerts::hosts::HostWatchRequest;
use crate::mail::alerts::settings::{AlertChange, AlertOverview};
use crate::mail::alerts::system::SettingsScreen;
use crate::mail::attachments::Handoff;
use crate::mail::commands::{self, MailAccess, MailCommandError, MailStatus};
use crate::mail::delivery::AlertDelivery;
use crate::mail::inbound::{self, InboundCompose};
use crate::mail::notices::{NoticeSync, ScheduledNotice};
use crate::mail::oauth::{OAuthCancelled, OAuthStarted};
use crate::mail::shell::MailShell;
use crate::push::registration::PushEnableResult;
use crate::runtime::{run, run_blocking};

/// JSON text in the bindings: the arguments, answers and error details of the mail engine have no
/// fixed shape.
pub type JsonValue = serde_json::Value;

uniffi::custom_type!(JsonValue, String, {
    remote,
    lower: |value| value.to_string(),
    try_lift: |text| Ok(serde_json::from_str(&text)?),
});

#[uniffi::remote(Enum)]
pub enum AlertMode {
    Off,
    All,
    People,
}

#[uniffi::remote(Enum)]
pub enum AlertPreview {
    SenderSubject,
    SenderOnly,
    Generic,
}

#[uniffi::remote(Record)]
pub struct AlertComputer {
    pub key: String,
    pub label: String,
}

/// [`MailCommandError`] as JavaScript gets it. `code` is stable; screens branch on it.
#[derive(Debug, Clone, PartialEq, thiserror::Error, uniffi::Error)]
pub enum MailCallError {
    #[error("{message}")]
    Refused {
        code: String,
        message: String,
        details: JsonValue,
    },
}

impl From<MailCommandError> for MailCallError {
    fn from(error: MailCommandError) -> Self {
        Self::Refused {
            code: error.code,
            message: error.message,
            details: error.details,
        }
    }
}

type Answer<T> = Result<T, MailCallError>;

/// Hears what the mail engine does.
#[uniffi::export(with_foreign)]
pub trait MailEvents: Send + Sync {
    /// One `MailEvent` as JSON, in order.
    fn on_event(&self, event_json: String);
}

/// The mail of the running app.
#[derive(uniffi::Object)]
pub struct Mail {
    access: MailAccess,
}

/// Opens the phone's mail for the app and runs what a launch owes: an existing store opens, a
/// sign-in that outlived the process finishes, alerts check in. JavaScript that was reloaded calls
/// it again: `shell` replaces the old one, and the subscriptions of the old page end.
#[uniffi::export]
pub async fn launch_mail(shell: Arc<dyn MailShell>) -> Answer<Arc<Mail>> {
    #[cfg(target_os = "ios")]
    let in_background = crate::mail::lifecycle_ios::in_background().await;
    #[cfg(not(target_os = "ios"))]
    let in_background = false;
    let access = run_blocking(move || {
        let host = commands::app_host()?;
        host.attach_shell(shell);
        host.events.clear();
        commands::on_launch(&host, in_background);
        Ok::<_, MailCommandError>(host.native_access())
    })
    .await?;
    Ok(Arc::new(Mail { access }))
}

impl Mail {
    /// Runs `work` on the runtime.
    async fn with<T, F>(&self, work: impl FnOnce(MailAccess) -> F) -> Answer<T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, MailCommandError>> + Send + 'static,
    {
        Ok(run(work(self.access.clone())).await?)
    }

    /// Runs `work`, which may block, off the calling thread.
    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(MailAccess) -> T + Send + 'static,
    ) -> T {
        let access = self.access.clone();
        run_blocking(move || work(access)).await
    }
}

#[uniffi::export]
impl Mail {
    /// The app left the foreground. Workers stop after a grace period.
    pub async fn entered_background(&self) {
        self.blocking(|mail| commands::on_background(mail.host()))
            .await
    }

    /// The app is in front again.
    pub async fn entered_foreground(&self) {
        self.blocking(|mail| commands::on_foreground(mail.host()))
            .await
    }

    /// Runs a method of the mail engine; the store opens on first use.
    pub async fn call(&self, method: String, args: JsonValue) -> Answer<JsonValue> {
        self.with(|mail| async move { mail.call(method, args).await })
            .await
    }

    pub async fn status(&self) -> Answer<MailStatus> {
        self.with(|mail| async move { mail.status().await }).await
    }

    /// Subscribes without creating or opening the store. The answer names the subscription.
    pub async fn subscribe(&self, events: Arc<dyn MailEvents>) -> u64 {
        let queue = EventQueue::new(move |event| events.on_event(event));
        self.blocking(move |mail| {
            mail.subscribe(Box::new(move |event| match serde_json::to_string(event) {
                Ok(json) => queue.send(json),
                Err(error) => {
                    eprintln!("a mail event was not delivered: {error}");
                    true
                }
            }))
        })
        .await
    }

    /// An event that was already on its way may still arrive.
    pub async fn unsubscribe(&self, subscription: u64) {
        self.blocking(move |mail| mail.unsubscribe(subscription))
            .await
    }

    /// Opens, saves or shares a fetched attachment. `false`: the user dismissed the sheet.
    pub async fn hand_off_attachment(&self, path: String, action: Handoff) -> Answer<bool> {
        self.with(|mail| async move { mail.hand_off(path, action).await })
            .await
    }

    /// The bytes of a fetched attachment, for inline previews.
    pub async fn read_attachment(&self, path: String) -> Answer<Vec<u8>> {
        self.with(|mail| async move { mail.read_attachment(path).await })
            .await
    }

    /// Deletes a store whose key is gone or unreadable. `confirmed` must be the user's answer.
    pub async fn reset(&self, confirmed: bool) -> Answer<()> {
        self.with(|mail| async move { mail.reset(confirmed).await })
            .await
    }

    /// The oldest share or mail link that waits for a compose screen. It is returned once.
    pub async fn take_inbound(&self) -> Answer<Option<InboundCompose>> {
        self.with(|mail| async move { mail.take_inbound().await })
            .await
    }

    /// iOS: keeps the mail links the app was opened with. `true` when something now waits for
    /// [`Self::take_inbound`].
    pub async fn links_opened(&self, links: Vec<String>) -> bool {
        self.blocking(move |mail| inbound::links_opened(mail.host(), &links))
            .await
    }

    /// Makes the due notices of scheduled sends match `notices`.
    pub async fn sync_notices(&self, notices: Vec<ScheduledNotice>) -> Answer<NoticeSync> {
        self.with(|mail| async move { mail.sync_notices(notices).await })
            .await
    }

    /// The text of the "not sent yet" notice, in the user's language.
    pub fn set_outbox_text(&self, title: String, body: String) {
        self.access.set_outbox_text(title, body);
    }

    /// Adds an account, or signs `reauthorize_account_id` in again. Resolves when that is done.
    pub async fn sign_in(
        &self,
        provider: String,
        reauthorize_account_id: Option<String>,
    ) -> Answer<OAuthStarted> {
        let account_id = reauthorize_account_id.unwrap_or_default();
        self.with(|mail| async move { mail.oauth_start(provider, account_id).await })
            .await
    }

    pub async fn cancel_sign_in(&self, state: String) -> Answer<OAuthCancelled> {
        self.with(|mail| async move { mail.oauth_cancel(state).await })
            .await
    }

    /// The code of a sign-in that failed with no call waiting for it. It is returned once.
    pub async fn take_sign_in_failure(&self) -> Answer<Option<String>> {
        self.with(|mail| async move { mail.oauth_take_failure().await })
            .await
    }

    /// The separate consent that Outlook new-mail alerts need.
    pub async fn consent_to_outlook_alerts(&self, account_id: String) -> Answer<()> {
        self.with(|mail| async move { mail.graph_alerts_consent(account_id).await })
            .await
    }

    /// A Google ID token for the relay, which `set_alert` and `select_alert_host` take.
    pub async fn google_id_token(&self, nonce: String) -> Answer<String> {
        self.with(|mail| async move { mail.google_id_token(nonce).await })
            .await
    }

    /// Asks for the notification permission and obtains the push token. Call it from a tap.
    pub async fn enable_push(&self) -> Answer<PushEnableResult> {
        self.with(|mail| async move { mail.enable_push().await })
            .await
    }

    pub async fn alert_overview(&self) -> Answer<AlertOverview> {
        self.with(|mail| async move { mail.alert_overview().await })
            .await
    }

    /// Saves the account's setting, then makes the relay follow it. `new_mail` is the localized
    /// "New mail".
    pub async fn set_alert(
        &self,
        account_id: String,
        mode: AlertMode,
        preview: AlertPreview,
        new_mail: String,
        google_id_token: Option<String>,
    ) -> Answer<AlertChange> {
        self.with(|mail| async move {
            mail.set_alert(account_id, mode, preview, new_mail, google_id_token)
                .await
        })
        .await
    }

    pub async fn set_alert_computer(
        &self,
        account_id: String,
        computer: Option<AlertComputer>,
    ) -> Answer<()> {
        self.with(|mail| async move { mail.set_alert_computer(account_id, computer).await })
            .await
    }

    pub async fn set_fast_alerts(
        &self,
        account_id: String,
        on: bool,
        consent_version: Option<u32>,
    ) -> Answer<AlertChange> {
        self.with(|mail| async move { mail.set_fast_alerts(account_id, on, consent_version).await })
            .await
    }

    pub async fn select_alert_host(
        &self,
        account_id: String,
        google_id_token: Option<String>,
    ) -> Answer<HostWatchRequest> {
        self.with(|mail| async move { mail.select_alert_host(account_id, google_id_token).await })
            .await
    }

    pub async fn remove_alert_host(&self, account_id: String) -> Answer<()> {
        self.with(|mail| async move { mail.remove_alert_host(account_id).await })
            .await
    }

    /// The accounts whose alerts wait for the user.
    pub async fn alerts_attention(&self) -> Answer<Vec<String>> {
        self.with(|mail| async move { mail.alerts_attention().await })
            .await
    }

    pub async fn alerts_delivery(&self) -> Answer<AlertDelivery> {
        self.with(|mail| async move { mail.alerts_delivery().await })
            .await
    }

    pub async fn open_alert_settings(&self, screen: SettingsScreen) -> Answer<()> {
        Ok(self
            .blocking(move |mail| mail.open_alert_settings(screen))
            .await?)
    }
}
