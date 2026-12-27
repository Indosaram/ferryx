//! Handing a scheduled send to another of the user's computers (`mailScheduleHandoffV1`).
//!
//! Exactly one device may ever claim a schedule.
//!
//! The device handing off moves its row `pending` -> `handing_off` before anything is
//! transferred, so no claim query selects it, and on acknowledgement -> `handed_off`, a
//! reference to the owner. It returns to `pending` only when the owner acknowledged
//! [`cancel`]; "not found" never returns it, because the request may still be on its way.
//!
//! The owner takes the schedule idempotently by its id. [`cancel`] tombstones an id it has not
//! seen, so a late request is refused, and never releases a schedule that may have been sent.
//!
//! Each handoff attempt has a fresh id, and every answer is applied only to the attempt it
//! belongs to.

use std::ffi::c_void;
use std::os::raw::c_char;

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    c_string, insert_scheduled, non_empty, refused, scheduler_delivery, send_later_status, wake_at,
    SendLaterChange, SendLaterRequest, SendMode,
};
use crate::error::{MailFfiError, Result};
use crate::ffi::read_api::{accept_read, accept_read_call, blocking_json, MahoMailReadCallback};
use ferryx_mail_core::smtp_client::ComposeAttachment;

/// Marks a definitive refusal in an error message.
pub const REFUSED: &str = "SCHEDULE_HANDOFF_REFUSED";

/// Largest total of decoded attachment bytes, about 14 MiB as base64.
pub const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;

/// Largest serialized [`HandoffRequest`]. It crosses as one escaped string argument of
/// `/api/v1/mail/call`, whose body limit is 32 MiB (`MAIL_CALL_BODY_MAX`); a row that could
/// never arrive must not leave the handing device.
const MAX_REQUEST_BYTES: usize = 20 * 1024 * 1024;

/// What crosses to the other computer. It names the account by address, because ids differ per
/// store, and carries no credential.
#[derive(Debug, Serialize, Deserialize)]
pub struct HandoffRequest {
    pub schedule_id: String,
    pub account_email: String,
    pub to: Vec<String>,
    pub cc: Option<Vec<String>>,
    pub bcc: Option<Vec<String>>,
    pub subject: String,
    pub body_text: Option<String>,
    pub body_html: Option<String>,
    pub scheduled_at: String,
    pub attachments: Option<Vec<ComposeAttachment>>,
    pub read_receipt: Option<bool>,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
}

/// The owner's answer: `not_found`, `pending`, `sending`, `sent`, `cancelled` (certainly not
/// sent and never will be), `failed` or `uncertain`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HandoffState {
    pub state: String,
    pub scheduled_at: Option<String>,
    pub error: Option<String>,
}

impl HandoffState {
    fn of(state: &str) -> Self {
        Self {
            state: state.to_string(),
            scheduled_at: None,
            error: None,
        }
    }
}

fn immediate(conn: &Connection) -> Result<Transaction<'_>> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}

/// Runs `work` with commits that survive a power loss. The store runs `synchronous=NORMAL`, which
/// may roll back the latest commits, and a lost tombstone or ownership mark could send twice.
fn durable<T>(conn: &Connection, work: impl FnOnce() -> Result<T>) -> Result<T> {
    conn.execute_batch("PRAGMA synchronous=FULL;")?;
    let outcome = work();
    conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
    outcome
}

fn check_size(attachments: Option<&[ComposeAttachment]>) -> Result<()> {
    let bytes: usize = attachments
        .unwrap_or_default()
        .iter()
        .map(|a| a.data.trim_end_matches('=').len() * 3 / 4)
        .sum();
    if bytes > MAX_ATTACHMENT_BYTES {
        return Err(refused("attachments are too large to hand off"));
    }
    Ok(())
}

/// Owner side: takes the schedule over, or returns the state it already has.
pub(crate) fn accept(conn: &Connection, request: HandoffRequest) -> Result<HandoffState> {
    durable(conn, || take_over(conn, request))
}

fn take_over(conn: &Connection, request: HandoffRequest) -> Result<HandoffState> {
    use base64::Engine;

    if Uuid::parse_str(&request.schedule_id).is_err() {
        return Err(refused("the schedule id is not a UUID"));
    }
    check_size(request.attachments.as_deref())?;
    for attachment in request.attachments.iter().flatten() {
        base64::engine::general_purpose::STANDARD
            .decode(&attachment.data)
            .map_err(|_| refused("an attachment is damaged"))?;
    }
    let account_id: String = conn
        .query_row(
            "SELECT id FROM accounts WHERE lower(email) = lower(?1) ORDER BY created_at LIMIT 1",
            [&request.account_email],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| refused("this computer does not have the sending account"))?;
    let id = request.schedule_id.clone();
    // A tombstoned or already known id answers with its state instead of an insert.
    let known = query(conn, &id)?;
    if known.state == "cancelled" {
        return Ok(known);
    }
    insert_scheduled(
        conn,
        &SendLaterRequest {
            account_id,
            to: request.to,
            cc: request.cc,
            bcc: request.bcc,
            subject: request.subject,
            body_text: request.body_text,
            body_html: request.body_html,
            scheduled_at: request.scheduled_at,
            attachments: request.attachments,
            read_receipt: request.read_receipt,
            in_reply_to: request.in_reply_to,
            references: request.references,
            mode: SendMode::Auto,
            schedule_id: Some(request.schedule_id),
        },
        true,
    )?;
    query(conn, &id)
}

/// Owner side: the state of a schedule id.
pub(crate) fn query(conn: &Connection, id: &str) -> Result<HandoffState> {
    let ledger: Option<(bool, bool)> = conn
        .query_row(
            "SELECT payload_hash IS NULL, maybe_sent FROM schedule_handoffs WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((tombstone, maybe_sent)) = ledger else {
        return Ok(HandoffState::of("not_found"));
    };
    if tombstone {
        return Ok(HandoffState::of("cancelled"));
    }
    let row: Option<(String, String, Option<String>)> = conn
        .query_row(
            "SELECT status, scheduled_at, last_error FROM send_later WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    // The row went away with its account: nobody can tell whether it was sent first.
    let Some((status, scheduled_at, error)) = row else {
        return Ok(HandoffState::of("uncertain"));
    };
    let state = match status.as_str() {
        "sending" if !scheduler_delivery::attempt_is_live(id) => "uncertain",
        "cancelled" if maybe_sent => "uncertain",
        other => other,
    };
    Ok(HandoffState {
        state: state.to_string(),
        scheduled_at: Some(scheduled_at),
        error,
    })
}

/// Owner side: stops the schedule. An unknown id is tombstoned. `cancelled` in the answer is the
/// only thing that lets the other device send it again; a live or possibly finished attempt is
/// reported as such.
pub(crate) fn cancel(conn: &Connection, id: &str) -> Result<HandoffState> {
    durable(conn, || tombstone(conn, id))
}

fn tombstone(conn: &Connection, id: &str) -> Result<HandoffState> {
    let tx = immediate(conn)?;
    tx.execute(
        "INSERT OR IGNORE INTO schedule_handoffs (id) VALUES (?1)",
        [id],
    )?;
    // `uncertain` and `sending` rows are left alone, so a repeated cancel answers the same.
    tx.execute(
        "UPDATE send_later SET status = 'cancelled'
         WHERE id = ?1 AND status IN ('pending', 'failed')",
        [id],
    )?;
    let state = query(&tx, id)?;
    tx.commit()?;
    Ok(state)
}

/// Handing side: blocks local sending and returns what to transfer. Repeating it for the same
/// computer returns the same id and content; it works offline, also for "copy to a new draft".
///
/// A non-empty `resume` is the handoff to repeat: it never starts a new one, so a resend that
/// raced a release cannot hand the row over again.
pub(crate) fn begin(
    conn: &Connection,
    id: &str,
    host: &str,
    label: &str,
    resume: &str,
) -> Result<HandoffRequest> {
    durable(conn, || mark_handing_off(conn, id, host, label, resume))
}

fn mark_handing_off(
    conn: &Connection,
    id: &str,
    host: &str,
    label: &str,
    resume: &str,
) -> Result<HandoffRequest> {
    let tx = immediate(conn)?;
    let (mut request, status, mode, handoff_id, handoff_host) = tx
        .query_row(
            "SELECT a.email, s.to_addresses, s.cc_addresses, s.bcc_addresses, s.subject,
                    s.body_text, s.body_html, s.scheduled_at, s.attachments_json, s.read_receipt,
                    s.in_reply_to, s.email_references, s.status, s.mode, s.handoff_id,
                    s.handoff_host
             FROM send_later s JOIN accounts a ON a.id = s.account_id WHERE s.id = ?1",
            [id],
            |r| {
                Ok((
                    RawRequest {
                        account_email: r.get(0)?,
                        to: r.get(1)?,
                        cc: r.get(2)?,
                        bcc: r.get(3)?,
                        subject: r.get(4)?,
                        body_text: r.get(5)?,
                        body_html: r.get(6)?,
                        scheduled_at: r.get(7)?,
                        attachments: r.get(8)?,
                        read_receipt: r.get(9)?,
                        in_reply_to: r.get(10)?,
                        references: r.get(11)?,
                    },
                    r.get::<_, String>(12)?,
                    r.get::<_, String>(13)?,
                    r.get::<_, Option<String>>(14)?,
                    r.get::<_, Option<String>>(15)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| refused("there is no such scheduled mail"))
        .and_then(|(raw, status, mode, handoff_id, handoff_host)| {
            Ok((raw.parse()?, status, mode, handoff_id, handoff_host))
        })?;
    request.schedule_id = match (status.as_str(), handoff_id) {
        ("handing_off" | "handed_off", Some(current))
            if handoff_host.as_deref() == Some(host)
                && (resume.is_empty() || resume == current) =>
        {
            current
        }
        ("pending", _) if mode == "confirm" && resume.is_empty() => {
            check_size(request.attachments.as_deref())?;
            if serde_json::to_vec(&request)?.len() > MAX_REQUEST_BYTES {
                return Err(refused("this mail is too large to hand off"));
            }
            let fresh = Uuid::new_v4().to_string();
            tx.execute(
                "UPDATE send_later SET status = 'handing_off', handoff_id = ?2, handoff_host = ?3,
                 handoff_label = ?4, last_error = NULL WHERE id = ?1",
                params![id, fresh, host, label],
            )?;
            fresh
        }
        _ => return Err(refused("this mail can no longer be handed off")),
    };
    tx.commit()?;
    Ok(request)
}

/// The stored columns of a row about to be handed off.
struct RawRequest {
    account_email: String,
    to: String,
    cc: Option<String>,
    bcc: Option<String>,
    subject: String,
    body_text: Option<String>,
    body_html: Option<String>,
    scheduled_at: String,
    attachments: Option<String>,
    read_receipt: Option<bool>,
    in_reply_to: Option<String>,
    references: Option<String>,
}

impl RawRequest {
    fn parse(self) -> Result<HandoffRequest> {
        let list = |raw: Option<String>| -> Result<Option<Vec<String>>> {
            Ok(raw.as_deref().map(serde_json::from_str).transpose()?)
        };
        let attachments: Option<Vec<ComposeAttachment>> = self
            .attachments
            .as_deref()
            .map(serde_json::from_str::<Option<Vec<ComposeAttachment>>>)
            .transpose()?
            .flatten();
        Ok(HandoffRequest {
            schedule_id: String::new(),
            account_email: self.account_email,
            to: serde_json::from_str(&self.to)?,
            cc: list(self.cc)?,
            bcc: list(self.bcc)?,
            subject: self.subject,
            body_text: self.body_text,
            body_html: self.body_html,
            scheduled_at: self.scheduled_at,
            attachments,
            read_receipt: self.read_receipt,
            in_reply_to: self.in_reply_to,
            references: self.references,
        })
    }
}

/// Handing side: applies the owner's answer to the handoff `handoff_id` of row `id`.
///
/// `released` is for an acknowledged cancel only. `dropped` removes the reference without ever
/// making the row sendable. The other states come from the owner.
pub(crate) fn settle(
    conn: &Connection,
    id: &str,
    handoff_id: &str,
    state: &str,
    scheduled_at: Option<&str>,
) -> Result<SendLaterChange> {
    let update = match state {
        "pending" | "sending" => "status = 'handed_off', last_error = NULL",
        "failed" => "status = 'handed_off', last_error = 'failed'",
        "uncertain" => "status = 'handed_off', last_error = 'uncertain'",
        "released" => {
            "status = 'pending', last_error = NULL, handoff_id = NULL, handoff_host = NULL,
             handoff_label = NULL"
        }
        "sent" => "status = 'sent', last_error = NULL, attachments_json = NULL",
        "dropped" => "status = 'cancelled'",
        _ => return Err(refused("unknown handoff state")),
    };
    let changed = conn.execute(
        &format!(
            "UPDATE send_later SET {update}, scheduled_at = COALESCE(?3, scheduled_at)
             WHERE id = ?1 AND handoff_id = ?2 AND status IN ('handing_off', 'handed_off')"
        ),
        params![id, handoff_id, scheduled_at],
    )? > 0;
    Ok(SendLaterChange {
        changed,
        cancelled: None,
        status: send_later_status(conn, id)?,
    })
}

fn with_store<T: Serialize + Send + 'static>(
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
    work: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
) -> bool {
    accept_read(callback, user_data, move |ctx| {
        blocking_json(move || {
            let conn = ctx
                .pool
                .get()
                .map_err(|e| MailFfiError::Pool(e.to_string()))?;
            work(&conn)
        })
    })
}

/// `AcceptScheduleHandoff(request_json) -> HandoffState`.
#[no_mangle]
pub extern "C" fn MahoMailAcceptScheduleHandoff(
    request_json: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(raw) = c_string(request_json, "request_json") else {
            return false;
        };
        let Ok(request) = serde_json::from_str::<HandoffRequest>(&raw) else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            let wake_ctx = std::sync::Arc::clone(&ctx);
            let due = request.scheduled_at.clone();
            let accepted = blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                accept(&conn, request)
            });
            Box::pin(async move {
                let json = accepted.await?;
                wake_at(wake_ctx, &due);
                Ok(json)
            })
        })
    })
}

/// `QueryScheduleHandoff(schedule_id) -> HandoffState`.
#[no_mangle]
pub extern "C" fn MahoMailQueryScheduleHandoff(
    schedule_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(id) = non_empty(schedule_id, "schedule_id") else {
            return false;
        };
        with_store(callback, user_data, move |conn| query(conn, &id))
    })
}

/// `CancelScheduleHandoff(schedule_id) -> HandoffState`.
#[no_mangle]
pub extern "C" fn MahoMailCancelScheduleHandoff(
    schedule_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(id) = non_empty(schedule_id, "schedule_id") else {
            return false;
        };
        with_store(callback, user_data, move |conn| cancel(conn, &id))
    })
}

/// `BeginScheduleHandoff(id, host, label, resume) -> HandoffRequest`; see [`begin`].
#[no_mangle]
pub extern "C" fn MahoMailBeginScheduleHandoff(
    id: *const c_char,
    host: *const c_char,
    label: *const c_char,
    resume: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let (Ok(id), Ok(host), Ok(label), Ok(resume)) = (
            non_empty(id, "id"),
            non_empty(host, "host"),
            c_string(label, "label"),
            c_string(resume, "resume"),
        ) else {
            return false;
        };
        with_store(callback, user_data, move |conn| {
            begin(conn, &id, &host, &label, &resume)
        })
    })
}

/// `SettleScheduleHandoff(id, handoff_id, state, scheduled_at) -> {changed, status}`;
/// an empty `scheduled_at` keeps the row's time.
#[no_mangle]
pub extern "C" fn MahoMailSettleScheduleHandoff(
    id: *const c_char,
    handoff_id: *const c_char,
    state: *const c_char,
    scheduled_at: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let (Ok(id), Ok(handoff_id), Ok(state), Ok(scheduled_at)) = (
            non_empty(id, "id"),
            non_empty(handoff_id, "handoff_id"),
            non_empty(state, "state"),
            c_string(scheduled_at, "scheduled_at"),
        ) else {
            return false;
        };
        with_store(callback, user_data, move |conn| {
            let time = Some(scheduled_at.as_str()).filter(|at| !at.is_empty());
            settle(conn, &id, &handoff_id, &state, time)
        })
    })
}

#[cfg(test)]
#[path = "schedule_handoff_tests.rs"]
mod tests;
