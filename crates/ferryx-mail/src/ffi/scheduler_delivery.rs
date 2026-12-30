//! Durable pending claims; transport completion alone may mark a schedule sent.
//!
//! Row lifecycle (`send_later.status`):
//! - `pending` -> `sending` by one atomic claim ([`claim`]).
//! - `sending` -> `sent` when the server accepted the message.
//! - `sending` -> `uncertain` when the connection broke after DATA: the message may or may not
//!   have gone out, so it is never retried automatically.
//! - `sending` -> `pending` (with `scheduled_at` pushed out by an exponential backoff) when the
//!   attempt failed BEFORE the message could have been accepted (network or authentication
//!   trouble, an OAuth refresh failure), up to [`MAX_PRESEND_ATTEMPTS`] attempts.
//! - `sending` -> `failed` for a permanent refusal (5xx, invalid address) or once the retry cap
//!   is reached.
//!
//! A `confirm` row (phones) is never claimed by the scheduler: only the user's explicit send
//! claims it. A failed pre-send attempt leaves its due time alone, so the user is asked again.
//!
//! A `sending` row that no task in this process is delivering ("stuck", e.g. after a crash) is
//! never replayed on its own; the user retries or cancels it.
//!
//! No database work runs on an async worker thread: every step goes through
//! [`db`], which takes the shared connection on a blocking thread and releases it before any
//! network I/O starts.
use std::collections::BTreeSet;
use std::sync::Mutex;

use crate::error::{MailFfiError, Result};
use crate::ffi::compose_api::{send_smtp_message, smtp_credentials_async, ComposeEmailRequest};
use ferryx_mail_core::error::AppError;
use rusqlite::{params, OptionalExtension};

/// Attempts (claims) a row gets for pre-send failures before it is marked `failed`.
pub(super) const MAX_PRESEND_ATTEMPTS: i64 = 8;
/// First retry delay; doubles per attempt up to [`RETRY_MAX_SECS`].
pub(super) const RETRY_BASE_SECS: i64 = 60;
pub(super) const RETRY_MAX_SECS: i64 = 30 * 60;

/// Rows a task in this process is delivering right now. A `sending` row not in here is stuck.
static IN_FLIGHT: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn in_flight() -> std::sync::MutexGuard<'static, BTreeSet<String>> {
    match IN_FLIGHT.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Whether a task in this process is delivering `id` right now.
pub(super) fn attempt_is_live(id: &str) -> bool {
    in_flight().contains(id)
}

/// Removes the in-flight mark when the attempt ends, however it ends.
struct InFlight(String);

impl Drop for InFlight {
    fn drop(&mut self) {
        in_flight().remove(&self.0);
    }
}

/// Runs `work` against the shared connection on a blocking thread.
async fn db<T, F>(ctx: &crate::state::AppCtx, work: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&rusqlite::Connection) -> Result<T> + Send + 'static,
{
    let pool = ctx.pool.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(|e| MailFfiError::Pool(e.to_string()))?;
        work(&conn)
    })
    .await
    .map_err(|e| MailFfiError::Internal(format!("scheduler database task: {e}")))?
}

fn claim(conn: &rusqlite::Connection, now: &str) -> Result<Option<String>> {
    // One SQL statement is the ownership boundary across concurrent ticks/processes.
    // A crashed owner leaves `sending`, which is deliberately never auto-replayed.
    Ok(conn
        .query_row(
            "UPDATE send_later SET status='sending', retry_count=retry_count+1, last_error=NULL
         WHERE id=(SELECT id FROM send_later WHERE status='pending' AND mode='auto'
           AND julianday(scheduled_at)<=julianday(?1)
           ORDER BY julianday(scheduled_at),id LIMIT 1) AND status='pending' RETURNING id",
            [now],
            |row| row.get(0),
        )
        .optional()?)
}

fn claim_confirmed(conn: &rusqlite::Connection, id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "UPDATE send_later SET status='sending', retry_count=retry_count+1, last_error=NULL
         WHERE id=?1 AND status='pending' AND mode='confirm' RETURNING id",
            [id],
            |row| row.get(0),
        )
        .optional()?)
}

fn request(conn: &rusqlite::Connection, id: &str) -> Result<ComposeEmailRequest> {
    let value = conn.query_row(
        "SELECT account_id,to_addresses,cc_addresses,bcc_addresses,subject,body_text,body_html,
         read_receipt,attachments_json,in_reply_to,email_references FROM send_later WHERE id=?1",
        [id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<bool>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<String>>(10)?,
            ))
        },
    )?;
    Ok(ComposeEmailRequest {
        account_id: value.0,
        to: serde_json::from_str(&value.1)?,
        cc: value.2.as_deref().map(serde_json::from_str).transpose()?,
        bcc: value.3.as_deref().map(serde_json::from_str).transpose()?,
        subject: value.4,
        body_text: value.5,
        body_html: value.6,
        read_receipt: value.7,
        // Rows of earlier versions hold the text `null` when nothing is attached.
        attachments: value
            .8
            .as_deref()
            .map(serde_json::from_str::<Option<_>>)
            .transpose()?
            .flatten(),
        preserve_attachments: false,
        in_reply_to: value.9,
        references: value.10,
    })
}

async fn deliver(ctx: &crate::state::AppCtx, id: &str) -> Result<()> {
    let id = id.to_owned();
    let req = db(ctx, move |conn| request(conn, &id)).await?;
    // Resolved without holding the connection across an OAuth token refresh.
    let creds = smtp_credentials_async(ctx, &req.account_id).await?;
    let from = creds.email.clone();
    let receipt = req.read_receipt.unwrap_or(false).then(|| from.clone());
    let oauth = matches!(creds.auth, crate::account::ImapAuth::OAuth2 { .. });
    send_smtp_message(
        creds,
        oauth,
        from,
        req.to,
        req.cc.unwrap_or_default(),
        req.bcc.unwrap_or_default(),
        req.subject,
        req.body_text,
        req.body_html,
        req.in_reply_to,
        req.references,
        receipt,
        req.attachments.unwrap_or_default(),
        None,
    )
    .await
}

/// Errors that happen before the server could have accepted the message and that may clear
/// up on their own (connectivity, a 4xx, a failing server, an expired login or token).
/// Permanent refusals (`Validation`), a broken stored secret and post-DATA uncertainty are
/// not retried.
pub(super) fn is_presend_transient(error: &MailFfiError) -> bool {
    matches!(
        error,
        MailFfiError::Core(AppError::Network(_) | AppError::Server(_) | AppError::Auth(_))
            | MailFfiError::OAuth2Refresh(_)
            | MailFfiError::MissingCredentials(_)
            | MailFfiError::Pool(_)
    )
}

/// Delay before attempt `attempts + 1`, `attempts` counting the claims made so far (>= 1).
pub(super) fn backoff_secs(attempts: i64) -> i64 {
    let exponent = (attempts.max(1) - 1).min(16) as u32;
    RETRY_BASE_SECS
        .saturating_mul(1_i64 << exponent)
        .min(RETRY_MAX_SECS)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    Sent,
    Uncertain(String),
    Retry(String),
    Failed(String),
}

fn outcome_of(result: Result<()>) -> Outcome {
    match result {
        Ok(()) => Outcome::Sent,
        Err(error @ MailFfiError::Core(AppError::DeliveryUncertain(_))) => {
            Outcome::Uncertain(error.to_string())
        }
        Err(error) if is_presend_transient(&error) => Outcome::Retry(error.to_string()),
        Err(error) => Outcome::Failed(error.to_string()),
    }
}

/// Persists the attempt's outcome. Returns the final status and the row's account when the
/// row was still this attempt's to finish.
fn record(
    conn: &rusqlite::Connection,
    id: &str,
    outcome: &Outcome,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<(String, String)>> {
    let row = match outcome {
        Outcome::Sent => conn
            .query_row(
                "UPDATE send_later SET status='sent', last_error=NULL, attachments_json=NULL
                 WHERE id=?1 AND status='sending' RETURNING status, account_id",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?,
        Outcome::Uncertain(error) | Outcome::Failed(error) => {
            let status = if matches!(outcome, Outcome::Uncertain(_)) {
                "uncertain"
            } else {
                "failed"
            };
            conn.query_row(
                "UPDATE send_later SET status=?2, last_error=?3
                 WHERE id=?1 AND status='sending' RETURNING status, account_id",
                params![id, status, error],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
        }
        Outcome::Retry(error) => {
            let attempts: Option<i64> = conn
                .query_row(
                    "SELECT retry_count FROM send_later WHERE id=?1 AND status='sending'",
                    params![id],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(attempts) = attempts else {
                return Ok(None);
            };
            if attempts >= MAX_PRESEND_ATTEMPTS {
                let error = format!("{error} (gave up after {attempts} attempts)");
                conn.query_row(
                    "UPDATE send_later SET status='failed', last_error=?2
                     WHERE id=?1 AND status='sending' RETURNING status, account_id",
                    params![id, error],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
            } else {
                let next = (now + chrono::Duration::seconds(backoff_secs(attempts))).to_rfc3339();
                conn.query_row(
                    "UPDATE send_later SET status='pending', last_error=?2,
                     scheduled_at=CASE mode WHEN 'confirm' THEN scheduled_at ELSE ?3 END
                     WHERE id=?1 AND status='sending' RETURNING status, account_id",
                    params![id, error, next],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
            }
        }
    };
    Ok(row)
}

/// Marks `id` live. Called while the claiming connection is still held, so nobody can see the
/// row as `sending` without also seeing that its attempt is live.
pub(super) fn mark_live(id: Option<String>) -> Option<String> {
    if let Some(id) = &id {
        in_flight().insert(id.clone());
    }
    id
}

/// Delivers a claimed row and records what happened.
async fn attempt(
    ctx: &crate::state::AppCtx,
    id: String,
    clock: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
    let _live = InFlight(id.clone());
    let outcome = outcome_of(deliver(ctx, &id).await);
    let record_id = id.clone();
    let recorded_outcome = outcome.clone();
    let finished = db(ctx, move |conn| {
        let row = record(conn, &record_id, &recorded_outcome, clock);
        // Cleared under the same connection hold as the status change.
        in_flight().remove(&record_id);
        row
    })
    .await?;
    let Some((status, account_id)) = finished else {
        return Ok(());
    };
    let error = match &outcome {
        Outcome::Sent => None,
        Outcome::Uncertain(e) | Outcome::Retry(e) | Outcome::Failed(e) => Some(e.as_str()),
    };
    let event = match status.as_str() {
        "sent" => "sendLaterSent",
        "uncertain" => "sendLaterUncertain",
        "failed" => "sendLaterFailed",
        // Back in the queue for a later attempt: nothing for the user yet.
        _ => return Ok(()),
    };
    super::emit_scheduler_event(event, &id, Some(&account_id), None, error);
    Ok(())
}

/// Delivers every `auto` row due at `now` (at most 50 per call).
pub(super) async fn run(ctx: &crate::state::AppCtx, now: &str) -> Result<()> {
    let clock = chrono::DateTime::parse_from_rfc3339(now)
        .map(|t| t.with_timezone(&chrono::Utc))
        .unwrap_or_else(|_| chrono::Utc::now());
    for _ in 0..50 {
        // Held over claim, delivery and record: a suspending host waits for all three.
        let _delivering = crate::sync::delivery_in_flight();
        let due = now.to_owned();
        let claimed = db(ctx, move |conn| Ok(mark_live(claim(conn, &due)?))).await?;
        let Some(id) = claimed else { break };
        attempt(ctx, id, clock).await?;
    }
    Ok(())
}

/// The user's explicit send of a `confirm` row. Returns whether this call claimed it: a repeated
/// tap, or a row that is no longer pending, sends nothing.
pub(super) async fn send_confirmed(ctx: &crate::state::AppCtx, id: &str) -> Result<bool> {
    let _delivering = crate::sync::delivery_in_flight();
    let wanted = id.to_owned();
    let claimed = db(ctx, move |conn| {
        Ok(mark_live(claim_confirmed(conn, &wanted)?))
    })
    .await?;
    let Some(id) = claimed else { return Ok(false) };
    attempt(ctx, id, chrono::Utc::now()).await?;
    Ok(true)
}

#[cfg(test)]
#[path = "scheduler_delivery_tests.rs"]
mod tests;
