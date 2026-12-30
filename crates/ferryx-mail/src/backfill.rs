// Copyright 2026 Maho Browser. All rights reserved.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use tokio_util::sync::CancellationToken;

use crate::account::{connect_mailbox, resolve_account_auth_pooled, safe_logout};
use crate::error::{MailFfiError, Result};
use crate::state::{AppCtx, SyncRegistry, WorkerHandle};
use ferryx_mail_core::mailbox::{MailboxBackend, MessageRef};

const BACKFILL_BATCH_SIZE: i64 = 50;
const BACKFILL_DELAY: Duration = Duration::from_millis(100);
const SUPERVISOR_BACKOFF_MAX: Duration = Duration::from_secs(60);

pub fn start_backfill_worker(ctx: Arc<AppCtx>, account_id: String) -> WorkerHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let wake = Arc::new(tokio::sync::Notify::new());
    let token = CancellationToken::new();
    let task = tokio::spawn(supervise_backfill(
        ctx,
        account_id,
        Arc::clone(&stop),
        token,
        Arc::clone(&wake),
    ));
    WorkerHandle {
        stop,
        tasks: vec![task],
        wake: Some(wake),
    }
}

async fn supervise_backfill(
    ctx: Arc<AppCtx>,
    account_id: String,
    stop: Arc<AtomicBool>,
    token: CancellationToken,
    wake: Arc<tokio::sync::Notify>,
) {
    let mut backoff = Duration::from_secs(1);
    while !stop.load(Ordering::SeqCst) {
        let attempt = std::panic::AssertUnwindSafe(backfill_loop(
            Arc::clone(&ctx),
            account_id.clone(),
            Arc::clone(&stop),
            token.child_token(),
            Arc::clone(&wake),
        ))
        .catch_unwind()
        .await;
        if stop.load(Ordering::SeqCst) {
            break;
        }
        match attempt {
            Ok(()) => break,
            Err(_) => {
                log::error!("[mail-ffi] backfill worker panicked for {account_id}; restarting")
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(SUPERVISOR_BACKOFF_MAX);
    }
    token.cancel();
}

async fn backfill_loop(
    ctx: Arc<AppCtx>,
    account_id: String,
    stop: Arc<AtomicBool>,
    token: CancellationToken,
    wake: Arc<tokio::sync::Notify>,
) {
    let session: Arc<std::sync::Mutex<Option<Box<dyn MailboxBackend>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let loop_session = Arc::clone(&session);
    let loop_account_id = account_id.clone();
    let loop_stop = Arc::clone(&stop);
    run_backfill_loop(&account_id, &stop, &token, &wake, move || {
        let ctx = Arc::clone(&ctx);
        let account_id = loop_account_id.clone();
        let stop = Arc::clone(&loop_stop);
        let session = Arc::clone(&loop_session);
        async move {
            let outcome =
                backfill_batch_reusing(ctx, &account_id, stop, Arc::clone(&session)).await;
            if !matches!(outcome, Ok(count) if count > 0) {
                close_cached_session(session).await;
            }
            outcome
        }
    })
    .await;
    close_cached_session(session).await;
}

async fn close_cached_session(session: Arc<std::sync::Mutex<Option<Box<dyn MailboxBackend>>>>) {
    let client = session
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(client) = client {
        let _ = tokio::task::spawn_blocking(move || safe_logout(client)).await;
    }
}

async fn run_backfill_loop<F, Fut>(
    account_id: &str,
    stop: &Arc<AtomicBool>,
    token: &CancellationToken,
    wake: &tokio::sync::Notify,
    mut batch: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<usize>>,
{
    let mut consecutive_errors = 0u32;
    let mut session_completed = 0u32;
    let mut active = false;
    while !stop.load(Ordering::SeqCst) && consecutive_errors < 5 {
        match batch().await {
            Ok(0) => {
                consecutive_errors = 0;
                if active {
                    crate::ffi::emit_backfill_event(
                        account_id,
                        "completed",
                        session_completed,
                        session_completed,
                        None,
                    );
                    session_completed = 0;
                    active = false;
                }
                tokio::select! {
                    _ = token.cancelled() => return,
                    () = wake.notified() => {}
                }
                continue;
            }
            Ok(count) => {
                consecutive_errors = 0;
                if !active {
                    active = true;
                    crate::ffi::emit_backfill_event(account_id, "started", 0, count as u32, None);
                }
                session_completed = session_completed.saturating_add(count as u32);
                crate::ffi::emit_backfill_event(
                    account_id,
                    "progress",
                    session_completed,
                    session_completed,
                    None,
                );
                log::info!("[mail-ffi] backfilled {count} bodies for {account_id}");
            }
            Err(err) => {
                consecutive_errors += 1;
                crate::ffi::emit_backfill_event(
                    account_id,
                    "error",
                    session_completed,
                    session_completed,
                    Some(&err.to_string()),
                );
                log::warn!("[mail-ffi] backfill batch failed for {account_id}: {err}");
            }
        }
        tokio::select! {
            _ = token.cancelled() => return,
            () = tokio::time::sleep(BACKFILL_DELAY) => {}
        }
    }
}

async fn backfill_batch_reusing(
    ctx: Arc<AppCtx>,
    account_id: &str,
    stop: Arc<AtomicBool>,
    session: Arc<std::sync::Mutex<Option<Box<dyn MailboxBackend>>>>,
) -> Result<usize> {
    let account_id = account_id.to_string();
    tokio::task::spawn_blocking(move || {
        let worker = BackfillWorker {
            registry: crate::state::registry(),
            account_id: &account_id,
            stop: &stop,
        };
        let mut cached = session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if cached
            .as_ref()
            .is_some_and(|client| client.is_connection_broken())
        {
            if let Some(broken) = cached.take() {
                safe_logout(broken);
            }
        }
        let outcome =
            backfill_batch_with_reusable_client(&ctx, &worker, &mut cached, connect_mailbox);
        if let Some(client) = cached {
            if outcome.is_ok() && !client.is_connection_broken() && !stop.load(Ordering::SeqCst) {
                *session
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(client);
            } else {
                safe_logout(client);
            }
        }
        outcome
    })
    .await
    .map_err(|e| MailFfiError::Internal(format!("backfill join error: {e}")))?
}

#[allow(dead_code)]
async fn backfill_batch(
    ctx: Arc<AppCtx>,
    account_id: &str,
    stop: Arc<AtomicBool>,
) -> Result<usize> {
    let session = Arc::new(std::sync::Mutex::new(None));
    let result = backfill_batch_reusing(ctx, account_id, stop, Arc::clone(&session)).await;
    close_cached_session(session).await;
    result
}

struct BackfillWorker<'a> {
    registry: &'a SyncRegistry,
    account_id: &'a str,
    stop: &'a Arc<AtomicBool>,
}

fn backfill_batch_with_connector<B: Into<Box<dyn MailboxBackend>>>(
    ctx: &AppCtx,
    worker: &BackfillWorker<'_>,
    connect: impl FnOnce(&crate::account::AccountAuth) -> Result<B>,
) -> Result<usize> {
    let mut cached: Option<Box<dyn MailboxBackend>> = None;
    let result = backfill_batch_with_reusable_client(ctx, worker, &mut cached, connect);
    if let Some(client) = cached {
        safe_logout(client);
    }
    result
}

fn backfill_batch_with_reusable_client<B: Into<Box<dyn MailboxBackend>>>(
    ctx: &AppCtx,
    worker: &BackfillWorker<'_>,
    cached_client: &mut Option<Box<dyn MailboxBackend>>,
    connect: impl FnOnce(&crate::account::AccountAuth) -> Result<B>,
) -> Result<usize> {
    if worker.stop.load(Ordering::SeqCst) {
        return Ok(0);
    }
    // The database is one connection behind a mutex, so the guard is scoped to
    // each database step and released for the length of the IMAP fetches.
    let emails = ctx.with_db(|conn| {
        Ok(
            ferryx_mail_core::services::email::get_emails_needing_body_fetch(
                conn,
                worker.account_id,
                BACKFILL_BATCH_SIZE,
            )?,
        )
    })?;
    if emails.is_empty() {
        return Ok(0);
    }
    let mut identities = ctx.with_db(|conn| {
        emails
            .into_iter()
            .map(|(email_id, folder_path, uid)| -> Result<_> {
                let uid = u32::try_from(uid)
                    .ok()
                    .filter(|uid| *uid > 0)
                    .ok_or(MailFfiError::InvalidArg("email has no valid IMAP UID"))?;
                type Identity = (String, Option<u32>, Option<String>, i64, bool);
                let (folder_id, epoch, remote_id, raw_size, has_attachments): Identity = conn
                    .query_row(
                        "SELECT e.folder_id,f.uid_validity,e.remote_id,e.raw_size,e.has_attachments
                 FROM emails e JOIN folders f
                 ON e.folder_id=f.id AND e.account_id=f.account_id
                 WHERE e.id=?1 AND e.account_id=?2 AND f.path=?3 AND e.uid=?4",
                        rusqlite::params![email_id, worker.account_id, folder_path, uid],
                        |row| {
                            Ok((
                                row.get(0)?,
                                row.get(1)?,
                                row.get(2)?,
                                row.get(3)?,
                                row.get(4)?,
                            ))
                        },
                    )?;
                let epoch = epoch
                    .filter(|epoch| *epoch > 0)
                    .ok_or(MailFfiError::InvalidArg("mailbox epoch is unavailable"))?;
                let size_hint = u64::try_from(raw_size).ok();
                Ok((
                    email_id,
                    folder_id,
                    folder_path,
                    MessageRef { uid, remote_id },
                    epoch,
                    size_hint,
                    has_attachments,
                ))
            })
            .collect::<Result<Vec<_>>>()
    })?;
    // Group by folder so `folder_epoch()` (which sends IMAP `SELECT`) runs once per folder
    // transition instead of once per email.
    if cached_client.is_none() {
        // Outside the lease: an OAuth2 refresh is an HTTP round trip (B6).
        let resolved =
            resolve_account_auth_pooled(&ctx.pool, &ctx.credential_key, worker.account_id)?;
        *cached_client = Some(connect(&resolved)?.into());
    }
    let client = cached_client
        .as_mut()
        .expect("backfill client must be connected");

    type HydratedRow = (
        String,
        String,
        String,
        u32,
        u32,
        Option<ferryx_mail_core::imap_client::BodyFetchWithMdn>,
    );
    let mut fetched_bodies: Vec<HydratedRow> = Vec::with_capacity(identities.len());

    // Group UID-addressed (IMAP) messages by (folder_path, epoch) for chunked
    // UID FETCH; keep remote_id-addressed (Graph/EWS) messages per-message with
    // size/attachment hints.
    let mut imap_groups: std::collections::BTreeMap<(String, u32), Vec<(String, String, u32)>> =
        std::collections::BTreeMap::new();
    let mut remote_items: Vec<(String, String, String, MessageRef, u32, Option<u64>, bool)> =
        Vec::new();
    for (email_id, folder_id, folder_path, message, epoch, size_hint, has_attachments) in identities
    {
        if message.remote_id.is_none() {
            imap_groups.entry((folder_path, epoch)).or_default().push((
                email_id,
                folder_id,
                message.uid,
            ));
        } else {
            remote_items.push((
                email_id,
                folder_id,
                folder_path,
                message,
                epoch,
                size_hint,
                has_attachments,
            ));
        }
    }

    let mut checked_folder_epoch: Option<(String, u32)> = None;
    for ((folder_path, epoch), items) in imap_groups {
        if worker.stop.load(Ordering::SeqCst) {
            break;
        }
        let epoch_already_verified = checked_folder_epoch
            .as_ref()
            .is_some_and(|(f, e)| f == &folder_path && *e == epoch);
        if !epoch_already_verified {
            if client.folder_epoch(&folder_path)? != epoch {
                return Err(MailFfiError::Internal(
                    "mailbox epoch changed before body fetch".into(),
                ));
            }
            checked_folder_epoch = Some((folder_path.clone(), epoch));
        }
        let uids: Vec<u32> = items.iter().map(|(_, _, uid)| *uid).collect();
        let mut fetched_map = client.fetch_bodies(&folder_path, &uids)?;
        for (email_id, folder_id, uid) in items {
            let body = fetched_map.remove(&uid).flatten();
            fetched_bodies.push((email_id, folder_id, folder_path.clone(), uid, epoch, body));
        }
    }

    remote_items.sort_by(|a, b| a.2.cmp(&b.2));
    for (email_id, folder_id, folder_path, message, epoch, size_hint, has_attachments) in
        remote_items
    {
        if worker.stop.load(Ordering::SeqCst) {
            break;
        }
        let epoch_already_verified = checked_folder_epoch
            .as_ref()
            .is_some_and(|(f, e)| f == &folder_path && *e == epoch);
        if !epoch_already_verified {
            if client.folder_epoch(&folder_path)? != epoch {
                return Err(MailFfiError::Internal(
                    "mailbox epoch changed before body fetch".into(),
                ));
            }
            checked_folder_epoch = Some((folder_path.clone(), epoch));
        }
        let body = client.fetch_body_hinted(&folder_path, &message, size_hint, has_attachments)?;
        fetched_bodies.push((email_id, folder_id, folder_path, message.uid, epoch, body));
    }

    if fetched_bodies.is_empty() || worker.stop.load(Ordering::SeqCst) {
        return Ok(0);
    }

    let email_ids: Vec<String> = fetched_bodies
        .iter()
        .map(|(email_id, ..)| email_id.clone())
        .collect();
    let committed = worker
        .registry
        .with_backfill_commit(worker.account_id, worker.stop, || {
            let mut conn = ctx
                .pool
                .get()
                .map_err(|e| MailFfiError::Pool(e.to_string()))?;
            let transaction =
                conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
            for (email_id, folder_id, folder_path, uid, epoch, body) in fetched_bodies {
                let current: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM emails e JOIN folders f
                     ON e.folder_id=f.id AND e.account_id=f.account_id
                     WHERE e.id=?1 AND e.account_id=?2 AND e.folder_id=?3
                     AND e.uid=?4 AND f.path=?5 AND f.uid_validity=?6)",
                    rusqlite::params![
                        email_id,
                        worker.account_id,
                        folder_id,
                        uid,
                        folder_path,
                        epoch
                    ],
                    |row| row.get(0),
                )?;
                if !current {
                    return Err(MailFfiError::Internal(
                        "mailbox identity changed during body fetch".into(),
                    ));
                }
                match body {
                    Some(body) => {
                        ferryx_mail_core::services::email::update_email_body(
                            &transaction,
                            &email_id,
                            body.body_text,
                            body.body_html,
                        )?;
                    }
                    None => {
                        transaction.execute(
                            "UPDATE emails SET body_fetched_at = ?1 WHERE id = ?2",
                            rusqlite::params![now, email_id],
                        )?;
                    }
                }
            }
            transaction.commit()?;
            Ok(())
        })?;
    if committed.is_none() {
        return Ok(0);
    }
    for email_id in &email_ids {
        crate::ffi::otp_api::maybe_emit_otp_for_email(ctx, worker.account_id, email_id);
    }
    Ok(email_ids.len())
}

#[cfg(test)]
#[path = "backfill_review_tests.rs"]
mod review_tests;

#[cfg(test)]
#[path = "backfill_lifecycle_tests.rs"]
mod lifecycle_tests;
