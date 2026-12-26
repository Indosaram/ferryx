//! Hub `MailSource` adapter over `ferryx-mail` and `ferryx-remote-gateway`'s mail lifecycle seam.

use std::time::Duration;

use ferryx_foundation::ipc_error::IpcError;
use ferryx_remote_gateway::mail_service::mail_gateway_service;

/// The hub inbox's view of the mail backend: every account's new inbox mail and stored bodies.
///
/// The hub opens the store only once mail has been used on this machine (the store file
/// exists), so a hub start on a machine without mail never creates a keystore entry or prompts
/// for one. Until then it sees no mail and its arrival watch waits for the owner to open mail.
/// Once the store exists, the hub's open is what brings sync and scheduled sends back after a
/// daemon restart; a failed open (a keyring still locked at boot) is retried with
/// `ensure_open`'s backoff.
pub struct HubMailSource;

/// Whether the store is open for the hub (see [`HubMailSource`]), opening an existing store.
async fn hub_store_open() -> bool {
    let mail = mail_gateway_service();
    let status = mail.status().await;
    if status.opened {
        return true;
    }
    status.configured && mail.ensure_open().await.is_ok()
}

fn hub_error(error: impl std::fmt::Display) -> ferryx_hub::error::HubError {
    ferryx_hub::error::HubError::message(format!("mail backend: {error}"))
}

#[async_trait::async_trait]
impl ferryx_hub::inbox_mail::MailSource for HubMailSource {
    async fn inbox_since(
        &self,
        after: ferryx_hub::inbox_mail::MailCursor,
        limit: usize,
    ) -> ferryx_hub::error::Result<Vec<ferryx_hub::inbox_mail::MailMessage>> {
        use ferryx_hub::inbox_mail::{DateTime, MailCursor, Utc};
        if !hub_store_open().await {
            return Ok(Vec::new());
        }
        // The cursor is the store's local insert order (A5): a future-dated, late or
        // same-second message can neither freeze nor slip past it.
        let (after_seq, not_before) = match after {
            MailCursor::Start => (0, None),
            MailCursor::Seq(seq) => (seq, None),
            MailCursor::LegacyDate(at) => (0, Some(at.to_rfc3339())),
        };
        let rows = ferryx_foundation::blocking::run_blocking(move || {
            let ctx =
                ferryx_mail::state::ctx().map_err(|error| IpcError::internal(error.to_string()))?;
            ferryx_mail::read::inbox_after_seq(&ctx, after_seq, not_before.as_deref(), limit as i64)
                .map_err(|error| IpcError::internal(error.to_string()))
        })
        .await
        .map_err(|error| hub_error(error.message))?;
        let parse = |value: &str| {
            DateTime::parse_from_rfc3339(value)
                .ok()
                .map(|at| at.with_timezone(&Utc))
        };
        Ok(rows
            .into_iter()
            .map(|row| {
                // Received no later than the store inserted it, so a future `Date` header is
                // clamped; an unreadable one falls back to the insert time.
                let inserted = parse(&row.inserted_at).unwrap_or_else(Utc::now);
                let received_at = parse(&row.date).map_or(inserted, |at| at.min(inserted));
                let sender = match row.from_name.filter(|name| !name.trim().is_empty()) {
                    Some(name) => format!("{name} <{}>", row.from_address),
                    None => row.from_address,
                };
                ferryx_hub::inbox_mail::MailMessage {
                    account_id: row.account_id,
                    account_email: row.account_email,
                    email_id: row.id,
                    message_id: row.message_id,
                    sender,
                    subject: row.subject,
                    snippet: row.snippet,
                    received_at,
                    category: row.smart_category,
                    seq: row.seq,
                }
            })
            .collect())
    }

    async fn excluded_accounts(&self) -> ferryx_hub::error::Result<Vec<String>> {
        // Nothing was collected while the store was closed, so there is nothing to purge.
        if !mail_gateway_service().status().await.opened {
            return Ok(Vec::new());
        }
        ferryx_foundation::blocking::run_blocking(|| {
            let ctx =
                ferryx_mail::state::ctx().map_err(|error| IpcError::internal(error.to_string()))?;
            ferryx_mail::read::ai_excluded_accounts(&ctx)
                .map_err(|error| IpcError::internal(error.to_string()))
        })
        .await
        .map_err(|error| hub_error(error.message))
    }

    async fn body(&self, email_id: &str) -> ferryx_hub::error::Result<Option<String>> {
        if !hub_store_open().await {
            return Ok(None);
        }
        let email_id = email_id.to_owned();
        ferryx_foundation::blocking::run_blocking(move || {
            let ctx =
                ferryx_mail::state::ctx().map_err(|error| IpcError::internal(error.to_string()))?;
            ferryx_mail::read::body_text(&ctx, &email_id)
                .map_err(|error| IpcError::internal(error.to_string()))
        })
        .await
        .map_err(|error| hub_error(error.message))
    }

    async fn arrival(&self) {
        let events = loop {
            if hub_store_open().await {
                break mail_gateway_service().wait_until_opened().await;
            }
            // Woken when the owner opens mail; the timeout retries an existing store whose
            // open failed (its backoff caps at a minute) and covers a wake that raced the check.
            if let Ok(events) = tokio::time::timeout(
                Duration::from_secs(60),
                mail_gateway_service().wait_until_opened(),
            )
            .await
            {
                break events;
            }
        };
        let mut events = events.subscribe();
        loop {
            match events.recv().await {
                Ok(ferryx_mail_proto::MailEvent::NewMail { .. }) => return,
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    return std::future::pending().await
                }
            }
        }
    }
}
