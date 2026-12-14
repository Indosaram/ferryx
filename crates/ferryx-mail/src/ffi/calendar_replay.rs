//! Serialized, bounded delivery of durable calendar mutation intents.
use crate::error::{MailFfiError, Result};
use crate::state::AppCtx;
use ferryx_mail_core::db::SqlitePool;
use ferryx_mail_core::error::AppError;
use ferryx_mail_core::services::offline_queue::PendingMutation;
use rusqlite::{params, OptionalExtension};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, Weak};

type AccountLocks = HashMap<(PathBuf, String), Weak<tokio::sync::Mutex<()>>>;
static LOCKS: OnceLock<Mutex<AccountLocks>> = OnceLock::new();

pub(crate) async fn lock(ctx: &AppCtx, account: &str) -> Result<tokio::sync::OwnedMutexGuard<()>> {
    let lock = {
        let mut locks = LOCKS
            .get_or_init(Mutex::default)
            .lock()
            .map_err(|_| MailFfiError::Internal("calendar replay lock poisoned".into()))?;
        locks.retain(|_, lock| lock.strong_count() > 0);
        let key = (ctx.db_path.clone(), account.to_owned());
        match locks.get(&key).and_then(Weak::upgrade) {
            Some(lock) => lock,
            None => {
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                locks.insert(key, Arc::downgrade(&lock));
                lock
            }
        }
    };
    Ok(lock.lock_owned().await)
}

fn map_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PendingMutation> {
    Ok(PendingMutation {
        id: row.get(0)?,
        account_id: row.get(1)?,
        email_uid: row.get(2)?,
        folder_path: row.get(3)?,
        mutation_type: row.get(4)?,
        target_folder: row.get(5)?,
        created_at: row.get(6)?,
        calendar_event_id: row.get(7)?,
        payload_json: row.get(8)?,
    })
}
const COLUMNS: &str = "id, account_id, email_uid, folder_path, mutation_type, target_folder, created_at, calendar_event_id, payload_json";

fn check_state(payload: &serde_json::Value) -> Result<()> {
    match payload
        .get("delivery_state")
        .and_then(serde_json::Value::as_str)
    {
        None | Some("pending") => Ok(()),
        _ => Err(AppError::DeliveryUncertain(
            "RSVP delivery requires reconciliation; automatic replay is disabled".into(),
        )
        .into()),
    }
}

/// Called under the account lock, before queue_calendar_mutation can replace an
/// existing event intent. An uncertain delivery cannot be made retryable by RSVP.
pub(super) fn check_existing(db: &rusqlite::Connection, account: &str, event: &str) -> Result<()> {
    let mut stmt = db.prepare("SELECT payload_json FROM pending_mutations WHERE account_id=?1 AND calendar_event_id=?2 AND mutation_type='calendar_rsvp_reply'")?;
    for payload in stmt.query_map(params![account, event], |r| r.get::<_, Option<String>>(0))? {
        let payload: serde_json::Value = serde_json::from_str(payload?.as_deref().unwrap_or(""))?;
        check_state(&payload)?;
    }
    Ok(())
}

/// A failure that proves nothing was sent: a definite pre-send failure or an SMTP rejection.
/// The intent stays queued for the next flush. In particular a spawn_blocking join failure is
/// not proof of no send.
pub(super) fn is_retryable(error: &MailFfiError) -> bool {
    matches!(
        error,
        MailFfiError::Core(AppError::Validation(_) | AppError::Network(_) | AppError::Auth(_))
    )
}

/// Whether the queued RSVP intent `id` still allows automatic replay. Unreadable state counts
/// as not replayable; it only decides whether a failure is reported.
async fn replayable_async(pool: SqlitePool, id: String) -> bool {
    tokio::task::spawn_blocking(move || {
        let Ok(db) = pool.get() else { return false };
        let payload = db
            .query_row(
                "SELECT payload_json FROM pending_mutations WHERE id=?1",
                [&id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional();
        match payload {
            Ok(Some(payload)) => {
                serde_json::from_str::<serde_json::Value>(payload.as_deref().unwrap_or(""))
                    .is_ok_and(|payload| check_state(&payload).is_ok())
            }
            _ => false,
        }
    })
    .await
    .unwrap_or(false)
}

/// Reports one RSVP reply transition to the UI with the event's title.
async fn notify_rsvp_async(
    pool: SqlitePool,
    account: &str,
    event_id: &str,
    state: &str,
    error: Option<&str>,
) {
    let lookup_id = event_id.to_owned();
    let summary = tokio::task::spawn_blocking(move || {
        pool.get()
            .ok()
            .and_then(|db| {
                db.query_row(
                    "SELECT summary FROM calendar_events WHERE id=?1",
                    [&lookup_id],
                    |r| r.get::<_, Option<String>>(0),
                )
                .ok()
                .flatten()
            })
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default();
    crate::ffi::emit_rsvp_reply_event(account, state, event_id, &summary, error);
}

pub(crate) async fn flush(ctx: &AppCtx, account: &str) -> Result<usize> {
    let _guard = lock(ctx, account).await?;
    let rows = {
        let pool = ctx.pool.clone();
        let account_owned = account.to_owned();
        tokio::task::spawn_blocking(move || -> Result<Vec<PendingMutation>> {
            let db = pool.get().map_err(|e| MailFfiError::Pool(e.to_string()))?;
            let mut stmt = db.prepare(&format!(
                "SELECT {COLUMNS} FROM pending_mutations WHERE account_id=?1 AND mutation_type LIKE 'calendar_%' ORDER BY created_at, id LIMIT 50"
            ))?;
            let rows = stmt
                .query_map([&account_owned], map_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
        .map_err(|e| MailFfiError::Internal(format!("calendar replay list task: {e}")))??
    };
    let mut delivered = 0;
    let mut errors = Vec::new();
    for row in rows {
        let rsvp_event = (row.mutation_type == "calendar_rsvp_reply")
            .then(|| row.calendar_event_id.clone().unwrap_or_default());
        // A reply awaiting reconciliation fails here on every flush; only the attempt that
        // turns automatic replay off is reported.
        let was_replayable = if rsvp_event.is_some() {
            replayable_async(ctx.pool.clone(), row.id.clone()).await
        } else {
            false
        };
        match replay_locked(ctx, &row).await {
            Ok(true) => {
                delivered += 1;
                if let Some(event_id) = &rsvp_event {
                    notify_rsvp_async(ctx.pool.clone(), account, event_id, "drained", None).await;
                }
            }
            Ok(false) => {}
            Err(error) => {
                if let Some(event_id) = &rsvp_event {
                    if was_replayable
                        && !is_retryable(&error)
                        && !replayable_async(ctx.pool.clone(), row.id.clone()).await
                    {
                        notify_rsvp_async(
                            ctx.pool.clone(),
                            account,
                            event_id,
                            "failed",
                            Some(&error.to_string()),
                        )
                        .await;
                    }
                }
                errors.push(format!("{} ({}): {}", row.id, row.mutation_type, error));
            }
        }
    }
    if delivered > 0 {
        crate::ffi::emit_pending_mutations_event(account, "flushed");
    }
    if !errors.is_empty() {
        return Err(MailFfiError::Internal(format!(
            "Pending mutation delivery failed: {}",
            errors.join("; ")
        )));
    }
    Ok(delivered)
}

/// Persist immediately before transport, after payload/credential validation.
/// Cancellation or process exit after this point requires reconciliation.
pub(crate) async fn mark_sending(ctx: &AppCtx, mutation: &PendingMutation) -> Result<()> {
    let mut payload: serde_json::Value =
        serde_json::from_str(mutation.payload_json.as_deref().unwrap_or(""))?;
    let object = payload
        .as_object_mut()
        .ok_or_else(|| AppError::Validation("RSVP payload must be an object".into()))?;
    object.insert("delivery_state".into(), "uncertain".into());
    let payload_str = payload.to_string();
    let pool = ctx.pool.clone();
    let id = mutation.id.clone();
    let account_id = mutation.account_id.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let db = pool.get().map_err(|e| MailFfiError::Pool(e.to_string()))?;
        db.execute(
            "UPDATE pending_mutations SET payload_json=?1 WHERE id=?2 AND account_id=?3",
            params![payload_str, id, account_id],
        )?;
        Ok(())
    })
    .await
    .map_err(|e| MailFfiError::Internal(format!("calendar replay mark_sending task: {e}")))??;
    Ok(())
}

/// The account lock must cover this entire operation, including SMTP and ack.
pub(super) async fn replay_locked(ctx: &AppCtx, snapshot: &PendingMutation) -> Result<bool> {
    // Never deliver from a stale caller snapshot: another sender may have acked
    // or marked uncertainty while this caller was waiting for the account lock.
    let mutation = {
        let pool = ctx.pool.clone();
        let id = snapshot.id.clone();
        let account_id = snapshot.account_id.clone();
        tokio::task::spawn_blocking(move || -> Result<Option<PendingMutation>> {
            let db = pool.get().map_err(|e| MailFfiError::Pool(e.to_string()))?;
            Ok(db
                .query_row(
                    &format!(
                        "SELECT {COLUMNS} FROM pending_mutations WHERE id=?1 AND account_id=?2"
                    ),
                    params![id, account_id],
                    map_row,
                )
                .optional()?)
        })
        .await
        .map_err(|e| MailFfiError::Internal(format!("calendar replay load task: {e}")))??
    };
    let Some(mutation) = mutation else {
        return Ok(false);
    };
    if mutation.mutation_type == "calendar_rsvp_reply" {
        let payload: serde_json::Value =
            serde_json::from_str(mutation.payload_json.as_deref().unwrap_or(""))?;
        check_state(&payload)?;
    }
    let result = super::deliver_calendar_mutation(ctx, &mutation).await;
    match result {
        Ok(()) => {
            let pool = ctx.pool.clone();
            let id = mutation.id.clone();
            let account_id = mutation.account_id.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                let db = pool.get().map_err(|e| MailFfiError::Pool(e.to_string()))?;
                db.execute(
                    "DELETE FROM pending_mutations WHERE id=?1 AND account_id=?2",
                    params![id, account_id],
                )?;
                Ok(())
            })
            .await
            .map_err(|e| MailFfiError::Internal(format!("calendar replay ack task: {e}")))??;
            Ok(true)
        }
        Err(error) => {
            if is_retryable(&error) {
                let pool = ctx.pool.clone();
                let payload_json = mutation.payload_json.clone();
                let id = mutation.id.clone();
                let account_id = mutation.account_id.clone();
                tokio::task::spawn_blocking(move || -> Result<()> {
                    let db = pool.get().map_err(|e| MailFfiError::Pool(e.to_string()))?;
                    db.execute(
                        "UPDATE pending_mutations SET payload_json=?1 WHERE id=?2 AND account_id=?3",
                        params![payload_json, id, account_id],
                    )?;
                    Ok(())
                })
                .await
                .map_err(|e| {
                    MailFfiError::Internal(format!("calendar replay retry update task: {e}"))
                })??;
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flush_and_replay_locked_offload_sqlite_via_spawn_blocking() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");
        let ctx = crate::test_support::ctx(crate::test_support::pool_with_seeded_data());
        rt.block_on(async {
            let delivered = flush(&ctx, "acc1").await.expect("empty flush succeeds");
            assert_eq!(delivered, 0);

            let missing = PendingMutation {
                id: "missing-id".to_string(),
                account_id: "acc1".to_string(),
                email_uid: None,
                folder_path: None,
                mutation_type: "calendar_rsvp_reply".to_string(),
                target_folder: None,
                created_at: "2026-01-01 00:00:00".to_string(),
                calendar_event_id: Some("evt-missing".to_string()),
                payload_json: Some("{}".to_string()),
            };
            let _guard = lock(&ctx, "acc1").await.expect("account lock");
            mark_sending(&ctx, &missing)
                .await
                .expect("mark_sending offloads via spawn_blocking");
            let replayed = replay_locked(&ctx, &missing)
                .await
                .expect("missing snapshot returns false");
            assert!(!replayed);
        });
    }
}
