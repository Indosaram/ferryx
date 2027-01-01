//! Commands over [`ferryx_mobile_ffi::mail`]. Each needs the per-launch token the `ferryx-mail`
//! protocol serves to the app origin only, and answers `{ code, message, details }` on refusal.

use std::sync::Arc;

use ferryx_mail::alert_policy::{AlertComputer, AlertMode, AlertPreview};
use ferryx_mail::host::MailEvent;
use ferryx_mobile_ffi::mail::alerts::hosts::HostWatchRequest;
use ferryx_mobile_ffi::mail::alerts::settings::{AlertChange, AlertOverview};
use ferryx_mobile_ffi::mail::alerts::system::SettingsScreen;
use ferryx_mobile_ffi::mail::attachments::Handoff;
use ferryx_mobile_ffi::mail::commands::{MailCommandError, MailHost, MailStatus};
use ferryx_mobile_ffi::mail::delivery::AlertDelivery;
use ferryx_mobile_ffi::mail::inbound::InboundCompose;
use ferryx_mobile_ffi::mail::notices::{NoticeSync, ScheduledNotice};
use ferryx_mobile_ffi::mail::oauth::{OAuthCancelled, OAuthStarted};
use ferryx_mobile_ffi::mail::shell::{MailShell, ShellError};
use ferryx_mobile_ffi::push::registration::PushEnableResult;
use serde_json::Value;
use tauri::ipc::Channel;
use tauri::{Emitter, State};

#[cfg(any(target_os = "ios", target_os = "android"))]
pub use ferryx_mobile_ffi::mail::alerts;
pub use ferryx_mobile_ffi::mail::{commands, gate};
#[cfg(target_os = "ios")]
pub use ferryx_mobile_ffi::mail::{inbound, keystore, lifecycle_ios, notices};

#[cfg(target_os = "ios")]
const INBOUND_EVENT: &str = "ferryx-mail:inbound";
/// A sign-in that no call was waiting for has finished; the page reloads its accounts.
const SIGN_IN_EVENT: &str = "ferryx-mail:sign-in";

type Mail<'a> = State<'a, Arc<MailHost>>;
type Answer<T> = Result<T, MailCommandError>;

fn refused(message: impl Into<String>) -> ShellError {
    ShellError::Refused {
        code: None,
        message: message.into(),
    }
}

/// The app around the mail engine.
pub struct Shell(pub tauri::AppHandle);

#[async_trait::async_trait]
impl MailShell for Shell {
    #[cfg(target_os = "ios")]
    async fn hand_off(
        &self,
        path: String,
        _name: String,
        _action: Handoff,
    ) -> Result<bool, ShellError> {
        use tauri::Manager;

        let window = self
            .0
            .get_webview_window("main")
            .ok_or_else(|| refused("the app has no window"))?;
        let mut outcome = crate::share::present(&window, path.into()).map_err(refused)?;
        Ok(outcome.recv().await.unwrap_or(false))
    }

    #[cfg(target_os = "android")]
    async fn hand_off(
        &self,
        path: String,
        name: String,
        action: Handoff,
    ) -> Result<bool, ShellError> {
        let method = match action {
            Handoff::Open => "open",
            Handoff::Save => "save",
            Handoff::Share => "share",
        };
        tauri::async_runtime::spawn_blocking(move || {
            crate::share::call_bridge(
                "com.ferryx.mobile.MailAttachmentBridge",
                method,
                &path,
                &name,
            )
        })
        .await
        .map_err(|error| refused(error.to_string()))?
        .map_err(|code| ShellError::Refused {
            code,
            message: "the attachment could not be handed over".to_string(),
        })
    }

    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    async fn hand_off(&self, _: String, _: String, _: Handoff) -> Result<bool, ShellError> {
        Err(ShellError::Refused {
            code: Some("ATTACHMENT_UNSUPPORTED".to_string()),
            message: "attachments are handed over only on iOS and Android".to_string(),
        })
    }

    /// The permission prompt; the token reaches the core through the APNs delegate.
    async fn enable_push(&self) -> Result<PushEnableResult, ShellError> {
        match crate::apns::request_push_permission(self.0.clone()).await {
            Ok(registration) => Ok(PushEnableResult {
                granted: true,
                token_stored: registration.is_some(),
            }),
            Err(reason) if reason.starts_with(crate::apns::PERMISSION_DENIED) => {
                Ok(PushEnableResult {
                    granted: false,
                    token_stored: false,
                })
            }
            Err(reason) => Err(refused(reason)),
        }
    }

    fn sign_in_finished(&self) {
        if let Err(error) = self.0.emit(SIGN_IN_EVENT, ()) {
            eprintln!("a finished sign-in was not announced: {error}");
        }
    }
}

/// Receives the URLs iOS opens the app with, at launch and while running.
pub fn inbound_plugin<R: tauri::Runtime>() -> tauri::plugin::TauriPlugin<R> {
    tauri::plugin::Builder::new("mail-inbound")
        .on_event(|_app, _event| {
            #[cfg(target_os = "ios")]
            if let tauri::RunEvent::Opened { urls } = _event {
                use tauri::Manager;

                let links: Vec<String> = urls.iter().map(ToString::to_string).collect();
                if inbound::links_opened(&_app.state::<Arc<MailHost>>(), &links) {
                    if let Err(error) = _app.emit(INBOUND_EVENT, ()) {
                        eprintln!("mail link was not announced: {error}");
                    }
                }
            }
        })
        .build()
}

#[tauri::command]
pub async fn cmd_mail_call(
    mail: Mail<'_>,
    launch: String,
    method: String,
    args: Value,
) -> Answer<Value> {
    mail.authorize(&launch)?.call(method, args).await
}

#[tauri::command]
pub async fn cmd_mail_status(mail: Mail<'_>, launch: String) -> Answer<MailStatus> {
    mail.authorize(&launch)?.status().await
}

/// Subscribes without creating or opening the store.
#[tauri::command]
pub fn cmd_mail_subscribe(
    mail: Mail<'_>,
    launch: String,
    on_event: Channel<MailEvent>,
) -> Answer<u64> {
    Ok(mail
        .authorize(&launch)?
        .subscribe(Box::new(move |event| on_event.send(event.clone()).is_ok())))
}

#[tauri::command]
pub fn cmd_mail_unsubscribe(mail: Mail<'_>, launch: String, subscription: u64) -> Answer<()> {
    mail.authorize(&launch)?.unsubscribe(subscription);
    Ok(())
}

#[tauri::command]
pub async fn cmd_mail_open_attachment(
    mail: Mail<'_>,
    launch: String,
    path: String,
) -> Answer<bool> {
    mail.authorize(&launch)?.hand_off(path, Handoff::Open).await
}

/// `false`: the user dismissed the sheet and nothing was saved.
#[tauri::command]
pub async fn cmd_mail_save_attachment(
    mail: Mail<'_>,
    launch: String,
    path: String,
) -> Answer<bool> {
    mail.authorize(&launch)?.hand_off(path, Handoff::Save).await
}

#[tauri::command]
pub async fn cmd_mail_share_attachment(
    mail: Mail<'_>,
    launch: String,
    path: String,
) -> Answer<bool> {
    mail.authorize(&launch)?
        .hand_off(path, Handoff::Share)
        .await
}

/// The bytes of a fetched attachment, for inline previews.
#[tauri::command]
pub async fn cmd_mail_read_attachment(
    mail: Mail<'_>,
    launch: String,
    path: String,
) -> Answer<tauri::ipc::Response> {
    let bytes = mail.authorize(&launch)?.read_attachment(path).await?;
    Ok(tauri::ipc::Response::new(bytes))
}

/// Deletes an unreadable store and its key once the user confirmed it.
#[tauri::command]
pub async fn cmd_mail_reset(mail: Mail<'_>, launch: String, confirmed: bool) -> Answer<()> {
    mail.authorize(&launch)?.reset(confirmed).await
}

#[tauri::command]
pub async fn cmd_mail_take_inbound(
    mail: Mail<'_>,
    launch: String,
) -> Answer<Option<InboundCompose>> {
    mail.authorize(&launch)?.take_inbound().await
}

#[tauri::command]
pub async fn cmd_mail_notice_sync(
    mail: Mail<'_>,
    launch: String,
    notices: Vec<ScheduledNotice>,
) -> Answer<NoticeSync> {
    mail.authorize(&launch)?.sync_notices(notices).await
}

/// The text of the "not sent yet" notice, in the user's language.
#[tauri::command]
pub fn cmd_mail_notice_outbox_text(
    mail: Mail<'_>,
    launch: String,
    title: String,
    body: String,
) -> Answer<()> {
    mail.authorize(&launch)?.set_outbox_text(title, body);
    Ok(())
}

#[tauri::command]
pub async fn cmd_mail_oauth_start(
    mail: Mail<'_>,
    launch: String,
    provider: String,
    reauthorize_account_id: String,
) -> Answer<OAuthStarted> {
    mail.authorize(&launch)?
        .oauth_start(provider, reauthorize_account_id)
        .await
}

/// The code of a sign-in that failed while no page was listening. It is returned once.
#[tauri::command]
pub async fn cmd_mail_oauth_take_failure(mail: Mail<'_>, launch: String) -> Answer<Option<String>> {
    mail.authorize(&launch)?.oauth_take_failure().await
}

#[tauri::command]
pub async fn cmd_mail_oauth_cancel(
    mail: Mail<'_>,
    launch: String,
    state: String,
) -> Answer<OAuthCancelled> {
    mail.authorize(&launch)?.oauth_cancel(state).await
}

/// The separate consent that Outlook new-mail alerts need.
#[tauri::command]
pub async fn cmd_mail_graph_alerts_consent(
    mail: Mail<'_>,
    launch: String,
    account_id: String,
) -> Answer<()> {
    mail.authorize(&launch)?
        .graph_alerts_consent(account_id)
        .await
}

/// A Google ID token for the relay.
#[tauri::command]
pub async fn cmd_mail_google_id_token(
    mail: Mail<'_>,
    launch: String,
    nonce: String,
) -> Answer<String> {
    mail.authorize(&launch)?.google_id_token(nonce).await
}

/// The "mail alerts" tap: asks for permission and obtains the push token.
#[tauri::command]
pub async fn cmd_mail_push_enable(mail: Mail<'_>, launch: String) -> Answer<PushEnableResult> {
    mail.authorize(&launch)?.enable_push().await
}

#[tauri::command]
pub async fn cmd_mail_alerts_attention(mail: Mail<'_>, launch: String) -> Answer<Vec<String>> {
    mail.authorize(&launch)?.alerts_attention().await
}

#[tauri::command]
pub async fn cmd_mail_alerts_delivery(mail: Mail<'_>, launch: String) -> Answer<AlertDelivery> {
    mail.authorize(&launch)?.alerts_delivery().await
}

#[tauri::command]
pub async fn cmd_mail_alerts_host_select(
    mail: Mail<'_>,
    launch: String,
    account_id: String,
    google_id_token: Option<String>,
) -> Answer<HostWatchRequest> {
    mail.authorize(&launch)?
        .select_alert_host(account_id, google_id_token)
        .await
}

#[tauri::command]
pub async fn cmd_mail_alerts_host_remove(
    mail: Mail<'_>,
    launch: String,
    account_id: String,
) -> Answer<()> {
    mail.authorize(&launch)?.remove_alert_host(account_id).await
}

#[tauri::command]
pub async fn cmd_mail_alert_overview(mail: Mail<'_>, launch: String) -> Answer<AlertOverview> {
    mail.authorize(&launch)?.alert_overview().await
}

/// Saves the account's setting, then makes the server side follow it. `new_mail` is the
/// localized "New mail". Gmail needs the ID token of `cmd_mail_google_id_token` when the account
/// has no mailbox yet.
#[tauri::command]
pub async fn cmd_mail_alert_set(
    mail: Mail<'_>,
    launch: String,
    account_id: String,
    mode: AlertMode,
    preview: AlertPreview,
    new_mail: String,
    google_id_token: Option<String>,
) -> Answer<AlertChange> {
    mail.authorize(&launch)?
        .set_alert(account_id, mode, preview, new_mail, google_id_token)
        .await
}

#[tauri::command]
pub async fn cmd_mail_alert_computer(
    mail: Mail<'_>,
    launch: String,
    account_id: String,
    computer: Option<AlertComputer>,
) -> Answer<()> {
    mail.authorize(&launch)?
        .set_alert_computer(account_id, computer)
        .await
}

/// The agree action (`on`, with the consent version the screen showed) or turning the switch off.
#[tauri::command]
pub async fn cmd_mail_alert_fast(
    mail: Mail<'_>,
    launch: String,
    account_id: String,
    on: bool,
    consent_version: Option<u32>,
) -> Answer<AlertChange> {
    mail.authorize(&launch)?
        .set_fast_alerts(account_id, on, consent_version)
        .await
}

#[tauri::command]
pub fn cmd_mail_alert_open_settings(
    mail: Mail<'_>,
    launch: String,
    screen: SettingsScreen,
) -> Answer<()> {
    mail.authorize(&launch)?.open_alert_settings(screen)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_tap_link_of_a_scheduled_send_is_an_accepted_link() {
        let link =
            ferryx_mobile_ffi::mail::notices::tap_link("0b0e6b3e-1111-4222-8333-abcdefabcdef");
        assert_eq!(crate::apns::validate_tap_url(&link), Some(link.clone()));
    }
}
