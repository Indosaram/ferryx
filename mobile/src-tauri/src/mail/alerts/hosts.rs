//! Selecting a paired computer as an account's watcher. The phone makes a delivery capability,
//! registers its hash at the relay and hands the capability to the computer over the paired
//! encrypted route (`PUT /api/v1/mail/watcher`, sent by the webview). Revoking removes the hash,
//! which is retried until the relay confirmed it.

use std::sync::Arc;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{client, gate, Alerts, AlertsError, NewMailbox, Relay, State, CONFIRM_WAIT};
use crate::mail::commands::{blocking, MailCommandError, MailHost};

/// What the webview sends to the selected computer.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostWatchRequest {
    pub account_email: String,
    pub phone_account_id: String,
    pub mailbox_handle: String,
    pub relay_url: String,
    pub capability: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostStatus {
    pub account_id: String,
    /// The computer is lost: the account is best effort until it returns.
    pub late: bool,
}

impl Alerts<'_> {
    /// Makes a computer the watcher of the account. Refused while the server watches it or still
    /// holds a record of having done so. `mailbox` is created when the account has none.
    pub fn select_host(
        &self,
        account_id: &str,
        account_email: &str,
        mailbox: &NewMailbox,
    ) -> Result<HostWatchRequest, AlertsError> {
        let refused = |code: &str| AlertsError::Relay {
            status: 409,
            code: code.to_string(),
        };
        if self.deletion_pending(account_id)? {
            return Err(refused("WATCH_DELETION_PENDING"));
        }
        // The switch counts before its upload got through.
        if self.fast_on(account_id)? {
            return Err(refused("SERVER_WATCH_ACTIVE"));
        }
        let entry = match self.mailbox(account_id)? {
            Some(entry) if entry.handle.is_some() => entry,
            _ => self.create_mailbox(account_id, mailbox)?,
        };
        if entry.fast {
            return Err(refused("SERVER_WATCH_ACTIVE"));
        }
        let handle = entry.handle.ok_or(AlertsError::NoMailbox)?;
        let _gate = gate();
        let mut state = self.load()?.ok_or(AlertsError::NoMailbox)?;
        // 256 bits.
        let capability = client::random_id() + &client::random_id();
        let body = json!({ "capabilityHash": STANDARD.encode(Sha256::digest(&capability)) });
        // A queued revocation must not remove the capability registered now.
        state.host_removals.retain(|queued| queued != &handle);
        // Saved first: a lost answer leaves a selection that can still be revoked.
        state.hosts.insert(account_id.to_string(), handle.clone());
        self.save(&state)?;
        let path = format!("/mailboxes/{handle}/host-watcher");
        let reply = self.request(&mut state, "PUT", &path, body.to_string())?;
        if reply.status != 200 {
            state.hosts.remove(account_id);
            self.save(&state)?;
            return Err(reply.error());
        }
        if let Some(mailbox) = state.mailboxes.get_mut(account_id) {
            mailbox.watch_state = reply.body["watchState"].as_str().map(str::to_string);
            mailbox.watch_state_num = reply.body["watchStateNum"].as_i64().unwrap_or(0);
        }
        self.save(&state)?;
        Ok(HostWatchRequest {
            account_email: account_email.to_string(),
            phone_account_id: account_id.to_string(),
            mailbox_handle: handle,
            relay_url: self.relay.url.clone(),
            capability,
        })
    }

    /// Revokes the account's computer, now or when the relay can be reached.
    pub fn remove_host(&self, account_id: &str) -> Result<(), AlertsError> {
        let _gate = gate();
        let Some(mut state) = self.load()? else {
            return Ok(());
        };
        let Some(handle) = state.hosts.remove(account_id) else {
            return Ok(());
        };
        state.host_removals.push(handle);
        self.save(&state)?;
        self.flush_host_removals(&mut state)
    }

    pub(super) fn flush_host_removals(&self, state: &mut State) -> Result<(), AlertsError> {
        if !state.confirmed {
            return Ok(());
        }
        for handle in state.host_removals.clone() {
            let path = format!("/mailboxes/{handle}/host-watcher");
            let reply = self.request(state, "DELETE", &path, String::new())?;
            if !matches!((reply.status, reply.code()), (204, _) | (404, "MAILBOX_NOT_FOUND")) {
                return Err(reply.error());
            }
            state.host_removals.retain(|queued| queued != &handle);
            self.save(state)?;
        }
        Ok(())
    }

    /// The accounts a computer watches.
    pub fn hosts(&self) -> Result<Vec<HostStatus>, AlertsError> {
        let Some(state) = self.load()? else {
            return Ok(Vec::new());
        };
        Ok(state
            .hosts
            .iter()
            .filter_map(|(account_id, handle)| {
                let mailbox = state.mailboxes.get(account_id)?;
                (mailbox.handle.as_ref() == Some(handle)).then(|| HostStatus {
                    account_id: account_id.clone(),
                    late: mailbox.watch_state.as_deref() != Some("active"),
                })
            })
            .collect())
    }
}

/// The address and mailbox kind of a stored account.
pub(super) fn account(account_id: &str) -> Result<(String, String), MailCommandError> {
    let unavailable = |error: String| MailCommandError::new("MAIL_UNAVAILABLE", error);
    let ctx = ferryx_mail::state::ctx().map_err(|error| unavailable(error.to_string()))?;
    let conn = ctx.pool.get().map_err(|error| unavailable(error.to_string()))?;
    let account = ferryx_mail::account::load_account(&conn, account_id)
        .map_err(|error| unavailable(error.to_string()))?;
    let provider = match account.auth_type.as_str() {
        "oauth2_gmail" => "gmail",
        "oauth2_outlook" => "outlook",
        _ if account.protocol == ferryx_mail_core::mailbox::MailProtocol::Pop3 => "pop3",
        _ => "imap",
    };
    Ok((account.email, provider.to_string()))
}

async fn on_alerts<T: Send + 'static>(
    mail: tauri::State<'_, Arc<MailHost>>,
    launch: &str,
    work: impl FnOnce(&Alerts) -> Result<T, MailCommandError> + Send + 'static,
) -> Result<T, MailCommandError> {
    mail.authorize(launch)?;
    let host = Arc::clone(mail.inner());
    blocking(move || {
        host.ensure_open()?;
        let platform = host.platform()?;
        work(&Alerts::new(platform.as_ref(), Relay::from_build()).waiting(CONFIRM_WAIT))
    })
    .await
}

fn failed(error: AlertsError) -> MailCommandError {
    MailCommandError::new(&error.code(), error.to_string())
}

/// Gmail needs the ID token of `cmd_mail_google_id_token` when the account has no mailbox yet.
#[tauri::command]
pub async fn cmd_mail_alerts_host_select(
    mail: tauri::State<'_, Arc<MailHost>>,
    launch: String,
    account_id: String,
    google_id_token: Option<String>,
) -> Result<HostWatchRequest, MailCommandError> {
    on_alerts(mail, &launch, move |alerts| {
        let (email, provider) = account(&account_id)?;
        let mailbox = NewMailbox {
            provider,
            google_id_token,
            ..NewMailbox::default()
        };
        if !alerts
            .mailbox(&account_id)
            .map_err(failed)?
            .is_some_and(|mailbox| mailbox.handle.is_some())
        {
            alerts.register_first().map_err(failed)?;
        }
        alerts
            .select_host(&account_id, &email, &mailbox)
            .map_err(failed)
    })
    .await
}

#[tauri::command]
pub async fn cmd_mail_alerts_host_remove(
    mail: tauri::State<'_, Arc<MailHost>>,
    launch: String,
    account_id: String,
) -> Result<(), MailCommandError> {
    on_alerts(mail, &launch, move |alerts| {
        alerts.remove_host(&account_id).map_err(failed)
    })
    .await
}

#[tauri::command]
pub async fn cmd_mail_alerts_hosts(
    mail: tauri::State<'_, Arc<MailHost>>,
    launch: String,
) -> Result<Vec<HostStatus>, MailCommandError> {
    on_alerts(mail, &launch, |alerts| alerts.hosts().map_err(failed)).await
}
