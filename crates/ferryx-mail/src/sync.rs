// Copyright 2026 Maho Browser. All rights reserved.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ferryx_mail_core::folder_normalize::{
    classify_folder, folder_type_to_string, is_visible_folder,
};
use ferryx_mail_core::imap_client::{FolderStatus, ImapEnvelope};
use ferryx_mail_core::mailbox::{
    store, ListRange, ListRequest, MailboxBackend, MessageList, MessageRef,
};
use futures::stream::{FuturesUnordered, StreamExt as _};
use futures::FutureExt as _;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::account::{
    connect_mailbox_with_retry_pooled, resolve_account_auth_pooled, safe_logout, AccountAuth,
};
use crate::error::{MailFfiError, Result};
use crate::state::{AppCtx, WorkerHandle};

const DEFAULT_SYNC_INTERVAL_MINUTES: u64 = 15;
#[path = "sync_reconciliation.rs"]
mod reconciliation;
static SYNC_INTERVAL_MINUTES: AtomicU64 = AtomicU64::new(DEFAULT_SYNC_INTERVAL_MINUTES);
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const SUPERVISOR_BACKOFF_MAX: Duration = Duration::from_secs(60);
const MAX_CONCURRENT_ACCOUNT_SYNCS: usize = 2;
const MAX_CONCURRENT_FOLDER_SYNCS: usize = 4;

static ACCOUNT_SYNC_SEMAPHORE: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| {
        Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_ACCOUNT_SYNCS))
    });
static FOLDER_SYNC_SEMAPHORE: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_FOLDER_SYNCS)));

#[derive(Clone)]
struct FolderSyncTarget {
    id: String,
    path: String,
    folder_type: String,
    last_synced_uid: u32,
    uid_validity: u32,
}

struct FolderFetchResult {
    folder: FolderSyncTarget,
    envelopes: Vec<ImapEnvelope>,
    server_uid_validity: u32,
    reconciliation: Vec<ImapEnvelope>,
    /// EXISTS of the mailbox when `reconciliation` was fetched.
    reconciliation_exists: u32,
    flag_snapshot: Option<reconciliation::Snapshot>,
    /// Set for backends that list by cursor rather than by UID.
    cursor: Option<CursorUpdate>,
    /// True when `ListRange::Before(oldest_uid)` returned empty with a matching epoch.
    history_exhausted_now: bool,
    /// Latest IMAP STATUS snapshot (when the server supports CONDSTORE/HIGHESTMODSEQ).
    folder_status: Option<FolderStatus>,
    /// True when STATUS matched the last synced snapshot and full fetch was skipped.
    unchanged: bool,
}

struct CursorUpdate {
    from: Option<String>,
    to: Option<String>,
    removed: Vec<String>,
    /// When the listing began, or the first part of an unfinished first listing, in Unix ms.
    /// `i64::MAX` when its messages carry no arrival time to compare with.
    started_ms: i64,
}

/// One listing of what changed since the stored cursor. The backend has no UID pages,
/// recent window or flag snapshot to reconcile.
fn fetch_by_cursor(
    client: &mut dyn MailboxBackend,
    folder: FolderSyncTarget,
    cursor: store::SyncCursor,
) -> Result<FolderFetchResult> {
    let started_ms = cursor
        .state
        .as_deref()
        .and_then(store::partial_listing)
        .map_or_else(
            || chrono::Utc::now().timestamp_millis(),
            |partial| partial.started_ms,
        );
    let range = ListRange::After(folder.last_synced_uid);
    let mut list = client.list_messages(
        &folder.path,
        ListRequest {
            range,
            sync_state: cursor.state.as_deref(),
            known_remote_ids: &cursor.known_remote_ids,
        },
    )?;
    let mut from = cursor.state;
    if folder.uid_validity != 0 && list.epoch != 0 && list.epoch != folder.uid_validity {
        // The stored cursor and ids belong to the old epoch.
        list = client.list_messages(&folder.path, ListRequest::range(range))?;
        from = None;
    }
    // Without server flags the mail is local (POP3) and no server can have refused a change.
    if client.capabilities().flags {
        reread(client, &folder.path, cursor.reread, &mut list);
    }
    Ok(FolderFetchResult {
        folder,
        envelopes: list.messages,
        server_uid_validity: list.epoch,
        reconciliation: Vec::new(),
        reconciliation_exists: list.exists,
        flag_snapshot: None,
        cursor: Some(CursorUpdate {
            from,
            // A backend without a cursor (POP3) dates mail by what its sender wrote.
            started_ms: list.sync_state.as_ref().map_or(i64::MAX, |_| started_ms),
            to: list.sync_state,
            removed: list.removed,
        }),
        history_exhausted_now: false,
        folder_status: None,
        unchanged: false,
    })
}

/// Adds to `list` what the server holds for messages whose local change it refused. One that
/// cannot be read stays marked for the next listing and does not hold this one up.
fn reread(
    client: &mut dyn MailboxBackend,
    folder_path: &str,
    remote_ids: Vec<String>,
    list: &mut MessageList,
) {
    for remote_id in remote_ids {
        let listed = |envelope: &ImapEnvelope| envelope.remote_id.as_ref() == Some(&remote_id);
        if list.removed.contains(&remote_id) || list.messages.iter().any(listed) {
            continue;
        }
        let message = MessageRef {
            uid: 0,
            remote_id: Some(remote_id.clone()),
        };
        match client.fetch_envelopes(folder_path, &[message]) {
            Ok(found) if found.is_empty() => list.removed.push(remote_id),
            Ok(found) => list.messages.extend(found),
            Err(error) => {
                log::warn!("[mail-ffi] a message could not be read again: {error}");
                if matches!(error, ferryx_mail_core::error::AppError::Network(_)) {
                    break;
                }
            }
        }
    }
}

/// The newest-page size of the reconciliation window.
const RECONCILIATION_PAGE: u32 = 500;

/// Consecutive LIST responses a known folder must be missing from before its
/// local copy, and every message cached in it, is deleted (B8).
const FOLDER_MISSING_LISTS_BEFORE_DELETE: u32 = 3;

/// Consecutive LIST misses per (database, account, folder path). In memory on
/// purpose: a restart starts counting again, which only delays a deletion.
static FOLDER_LIST_MISSES: std::sync::LazyLock<
    std::sync::Mutex<HashMap<(String, String, String), u32>>,
> = std::sync::LazyLock::new(Default::default);

/// Last successfully synced IMAP STATUS `(UIDVALIDITY, UIDNEXT, MESSAGES, HIGHESTMODSEQ)`
/// per `(database, account_id, folder_id)`. In memory only so no DB migration is required;
/// on restart the first pass refreshes normally and repopulates the cache.
static FOLDER_STATUS_CACHE: std::sync::LazyLock<
    std::sync::Mutex<HashMap<(String, String, String), FolderStatus>>,
> = std::sync::LazyLock::new(Default::default);

pub fn start_sync_worker(ctx: Arc<AppCtx>, account_id: String) -> WorkerHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let token = CancellationToken::new();
    let sync_task = spawn_supervised(
        "sync",
        ctx.clone(),
        account_id.clone(),
        Arc::clone(&stop),
        token.clone(),
        sync_loop,
    );
    let idle_task = spawn_supervised("idle", ctx, account_id, Arc::clone(&stop), token, idle_loop);
    WorkerHandle {
        stop,
        tasks: vec![sync_task, idle_task],
        wake: None,
    }
}

fn spawn_supervised<Fut, F>(
    name: &'static str,
    ctx: Arc<AppCtx>,
    account_id: String,
    stop: Arc<AtomicBool>,
    token: CancellationToken,
    run: F,
) -> tokio::task::JoinHandle<()>
where
    Fut: std::future::Future<Output = ()> + Send + 'static,
    F: Fn(Arc<AppCtx>, String, Arc<AtomicBool>, CancellationToken) -> Fut + Send + Sync + 'static,
{
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(1);
        while !stop.load(Ordering::SeqCst) {
            let attempt = std::panic::AssertUnwindSafe(run(
                Arc::clone(&ctx),
                account_id.clone(),
                Arc::clone(&stop),
                token.child_token(),
            ))
            .catch_unwind()
            .await;
            if stop.load(Ordering::SeqCst) {
                break;
            }
            match attempt {
                Ok(()) => backoff = Duration::from_secs(1),
                Err(_) => {
                    log::error!("[mail-ffi] {name} worker panicked for {account_id}; restarting");
                }
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(SUPERVISOR_BACKOFF_MAX);
        }
        token.cancel();
    })
}

fn is_auth_error(err: &MailFfiError) -> bool {
    crate::account::is_auth_error(err)
}

/// The server could not be reached: a network failure that is not a sign-in refusal.
fn is_connection_error(err: &MailFfiError) -> bool {
    matches!(
        err,
        MailFfiError::Core(ferryx_mail_core::error::AppError::Network(_))
    ) && !is_auth_error(err)
}

async fn sync_loop(
    ctx: Arc<AppCtx>,
    account_id: String,
    stop: Arc<AtomicBool>,
    token: CancellationToken,
) {
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        match sync_account_once(Arc::clone(&ctx), &account_id).await {
            Ok(inserted) => {
                log::info!("[mail-ffi] sync completed for {account_id}: {inserted} new messages");
            }
            Err(err) => {
                log::warn!("[mail-ffi] sync failed for {account_id}: {err}");
                if is_auth_error(&err) && !matches!(err, MailFfiError::OAuth2Refresh(_)) {
                    crate::ffi::emit_reauth_event(&account_id, "unknown", &err.to_string());
                }
            }
        }
        tokio::select! {
            _ = token.cancelled() => return,
            () = tokio::time::sleep(Duration::from_secs(
                SYNC_INTERVAL_MINUTES.load(Ordering::Relaxed) * 60,
            )) => {}
        }
    }
}

pub fn set_sync_interval_minutes(minutes: u64) -> bool {
    if !matches!(minutes, 5 | 15 | 30 | 60) {
        return false;
    }
    SYNC_INTERVAL_MINUTES.store(minutes, Ordering::Relaxed);
    true
}

#[cfg(test)]
mod sync_interval_tests {
    use super::*;

    #[test]
    fn accepts_only_canonical_minute_intervals() {
        for minutes in [5, 15, 30, 60] {
            assert!(set_sync_interval_minutes(minutes));
            assert_eq!(SYNC_INTERVAL_MINUTES.load(Ordering::Relaxed), minutes);
        }
        for minutes in [0, 1, 14, 61, 900] {
            assert!(!set_sync_interval_minutes(minutes));
        }
    }
}

async fn idle_loop(
    ctx: Arc<AppCtx>,
    account_id: String,
    stop: Arc<AtomicBool>,
    token: CancellationToken,
) {
    let persistent_client: Arc<std::sync::Mutex<Option<Box<dyn MailboxBackend>>>> =
        Arc::new(std::sync::Mutex::new(None));
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let idle = idle_wait_once_with_client(
            Arc::clone(&ctx),
            &account_id,
            Arc::clone(&persistent_client),
        )
        .await;
        match idle {
            Ok(true) => {
                let _ = sync_account_once(Arc::clone(&ctx), &account_id).await;
            }
            Ok(false) => {}
            Err(err) => {
                log::warn!("[mail-ffi] idle failed for {account_id}: {err}");
                if is_auth_error(&err) && !matches!(err, MailFfiError::OAuth2Refresh(_)) {
                    crate::ffi::emit_reauth_event(&account_id, "unknown", &err.to_string());
                }
            }
        }
        tokio::select! {
            _ = token.cancelled() => break,
            () = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }
    let _ = tokio::task::spawn_blocking(move || {
        let held = persistent_client
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(client) = held {
            safe_logout(client);
        }
    })
    .await;
}

/// Keeps the time the account's alert status shows. A failed write only leaves the older time.
async fn record_checked(ctx: &Arc<AppCtx>, account_id: &str) {
    let ctx = Arc::clone(ctx);
    let account_id = account_id.to_string();
    let outcome = spawn_blocking_result("last check", move || {
        ctx.with_db(|conn| crate::alert_policy::record_checked(conn, &account_id))
    })
    .await;
    if let Err(error) = outcome {
        log::warn!("the last mail check was not recorded: {error}");
    }
}

/// One sync pass of an account, reported as `sync {accountId, state, error}`
/// events (contract C1): `started`, then `finished` or `error`. Carried by the
/// generic backend event callback with the state in the `provider` slot and
/// the error text in `reason`. Each pass also reports whether the server was reachable
/// (`connection`); a failure that is not a network one leaves that state as it was.
pub async fn sync_account_once(ctx: Arc<AppCtx>, account_id: &str) -> Result<usize> {
    crate::ffi::emit_event("sync", account_id, "started", "");
    let result = sync_account_pass(Arc::clone(&ctx), account_id).await;
    match &result {
        Ok(_) => {
            record_checked(&ctx, account_id).await;
            crate::ffi::emit_event("sync", account_id, "finished", "");
            crate::ffi::emit_connection_event(account_id, true);
            let unread_ctx = Arc::clone(&ctx);
            let _ = tokio::task::spawn_blocking(move || {
                crate::ffi::emit_unread_changed_for_ctx(&unread_ctx);
            })
            .await;
        }
        Err(error) => {
            crate::ffi::emit_event("sync", account_id, "error", &error.to_string());
            if is_connection_error(error) {
                crate::ffi::emit_connection_event(account_id, false);
            }
        }
    }
    result
}

/// Delivery flushes under way, each on its own task.
static FLUSHES: std::sync::LazyLock<tokio::sync::watch::Sender<usize>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(0).0);

pub(crate) struct FlushInFlight;

impl Drop for FlushInFlight {
    fn drop(&mut self) {
        FLUSHES.send_modify(|count| *count -= 1);
    }
}

/// Counts a delivery as under way until the returned guard drops, so [`flushes_settled`] waits
/// for it.
pub(crate) fn delivery_in_flight() -> FlushInFlight {
    FLUSHES.send_modify(|count| *count += 1);
    FlushInFlight
}

/// Runs `work` on its own task. `stop_workers` aborts the sync workers, and a delivery cut off
/// between the server accepting a message and the store recording it would lose its outcome or
/// be sent again; aborting the caller only stops waiting for `work`.
async fn finish_despite_abort(work: impl std::future::Future<Output = ()> + Send + 'static) {
    let guard = delivery_in_flight();
    let task = tokio::spawn(async move {
        let _guard = guard;
        work.await;
    });
    if let Err(error) = task.await {
        log::error!("[mail-ffi] delivery flush failed: {error}");
    }
}

/// Resolves once no delivery flush is under way.
pub(crate) async fn flushes_settled() {
    // The sender is a static, so the channel cannot close.
    let _ = FLUSHES.subscribe().wait_for(|count| *count == 0).await;
}

#[cfg(test)]
mod flush_shutdown_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn an_aborted_worker_does_not_cut_off_its_flush() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let worker = tokio::spawn(finish_despite_abort(async move {
            let _ = started_tx.send(());
            let _ = release_rx.await;
            let _ = done_tx.send(());
        }));
        started_rx.await.expect("flush started");
        worker.abort();
        assert!(worker.await.expect_err("aborted").is_cancelled());

        release_tx.send(()).expect("the flush still waits");
        tokio::time::timeout(Duration::from_secs(5), done_rx)
            .await
            .expect("flush deadline")
            .expect("flush finished");
        tokio::time::timeout(Duration::from_secs(5), flushes_settled())
            .await
            .expect("settle deadline");
    }
}

async fn sync_account_pass(ctx: Arc<AppCtx>, account_id: &str) -> Result<usize> {
    let _account_permit = Arc::clone(&ACCOUNT_SYNC_SEMAPHORE)
        .acquire_owned()
        .await
        .map_err(|_| MailFfiError::Internal("account sync semaphore closed".into()))?;
    let account_id = account_id.to_string();
    // Deliver queued intents first, so the fetch below sees the server after
    // them; whatever stays queued keeps hiding only its own UIDs.
    let (flush_ctx, flush_account) = (Arc::clone(&ctx), account_id.clone());
    finish_despite_abort(async move {
        let (ctx, account_id) = (flush_ctx, flush_account);
        if let Err(error) = crate::ffi::write_api::flush_pending_mail(&ctx, &account_id).await {
            log::info!("[mail-ffi] pending mail intents for {account_id} stay queued: {error}");
        }
        // Calendar intents queued offline (RSVP replies, event changes) go out on the same pass.
        if let Err(error) =
            crate::ffi::calendar_api::calendar_replay::flush(&ctx, &account_id).await
        {
            log::info!("[mail-ffi] pending calendar intents for {account_id} stay queued: {error}");
        }
        // Outgoing mail queued while offline also drains on the sync pass.
        if let Err(error) =
            crate::ffi::compose_api::flush_outbox_for_account(&ctx, Some(&account_id)).await
        {
            log::info!("[mail-ffi] queued outbox items for {account_id} stay queued: {error}");
        }
    })
    .await;
    // No database lease is held across the network: credential resolution
    // (including an OAuth2 refresh) and the IMAP connect take their own short
    // leases (B6).
    let auth_ctx = Arc::clone(&ctx);
    let auth_account_id = account_id.clone();
    let resolved = spawn_blocking_result("auth", move || {
        resolve_account_auth_pooled(&auth_ctx.pool, &auth_ctx.credential_key, &auth_account_id)
    })
    .await?;

    let (folder_metadata, resolved, folder_ids) =
        list_remote_folders(Arc::clone(&ctx), resolved, None).await?;
    let folder_ids = folder_ids.map(Arc::new);
    let folders = store_folder_list(Arc::clone(&ctx), account_id.clone(), folder_metadata).await?;

    let mut pending = FuturesUnordered::new();
    for folder in folders {
        let ctx = Arc::clone(&ctx);
        let resolved = resolved.clone();
        pending.push(sync_folder(ctx, resolved, folder, folder_ids.clone()));
    }

    let mut inserted = 0usize;
    while let Some(result) = pending.next().await {
        let (folder, folder_inserted, arrivals) = result?;
        inserted += folder_inserted;
        emit_arrivals(&ctx, &account_id, &folder, folder_inserted, arrivals).await;
        if let Some(next) = unfinished_listing(Arc::clone(&ctx), folder).await? {
            pending.push(sync_folder(
                Arc::clone(&ctx),
                resolved.clone(),
                next,
                folder_ids.clone(),
            ));
        }
    }
    Ok(inserted)
}

async fn list_remote_folders(
    ctx: Arc<AppCtx>,
    mut resolved: AccountAuth,
    deadline: Option<std::time::Instant>,
) -> Result<(
    Vec<ferryx_mail_core::folder_normalize::FolderMetadata>,
    AccountAuth,
    Option<std::collections::HashMap<String, String>>,
)> {
    spawn_blocking_result("folder fetch", move || {
        ferryx_mail_core::imap_client::with_socket_deadline(deadline, || {
            let mut client =
                connect_mailbox_with_retry_pooled(&ctx.pool, &ctx.credential_key, &mut resolved)?;
            let folders = client.list_folders();
            let folder_ids = client.take_folder_ids();
            safe_logout(client);
            Ok((folders?, resolved, folder_ids))
        })
    })
    .await
}

/// Mirrors one LIST response into the store and returns the folders to sync.
async fn store_folder_list(
    ctx: Arc<AppCtx>,
    account_id: String,
    folder_metadata: Vec<ferryx_mail_core::folder_normalize::FolderMetadata>,
) -> Result<Vec<FolderSyncTarget>> {
    spawn_blocking_result("folder write", move || {
        let mut conn = ctx
            .pool
            .get()
            .map_err(|e| MailFfiError::Pool(e.to_string()))?;
        let missing = sync_folders(&mut conn, &account_id, &folder_metadata)?;
        let mut folders = sync_targets(&conn, &account_id)?;
        // A folder this LIST did not return cannot be selected; keep its cache
        // untouched until it is listed again or deleted for good.
        folders.retain(|folder| !missing.contains(&folder.path));
        Ok(folders)
    })
    .await
}

async fn emit_arrivals(
    ctx: &Arc<AppCtx>,
    account_id: &str,
    folder: &FolderSyncTarget,
    inserted: usize,
    arrivals: Vec<NewMailArrival>,
) {
    if !should_emit_new_mail(&folder.folder_type, inserted) {
        return;
    }
    for arrival in arrivals {
        crate::ffi::emit_new_mail_event(
            account_id,
            &arrival.email_id,
            &arrival.message_id,
            &arrival.sender,
            &arrival.subject,
            &arrival.category,
            arrival.cursor,
            arrival.epoch,
        );
        let otp_ctx = Arc::clone(ctx);
        let otp_account = account_id.to_string();
        let otp_email = arrival.email_id.clone();
        let _ = tokio::task::spawn_blocking(move || {
            crate::ffi::otp_api::maybe_emit_otp_for_email(&otp_ctx, &otp_account, &otp_email);
        })
        .await;
    }
}

async fn spawn_blocking_result<T, F>(operation: &'static str, work: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| MailFfiError::Internal(format!("{operation} join error: {e}")))?
}

/// Mirrors one LIST response into the folder table and returns the paths of
/// known folders it did not include.
///
/// A folder is only deleted (with every message cached in it, through the
/// `emails.folder_id` cascade) after [`FOLDER_MISSING_LISTS_BEFORE_DELETE`]
/// consecutive LISTs missed it, never on a LIST that looks truncated (no
/// visible folder, no INBOX, or half of the known folders gone at once), and
/// never while it still holds an undelivered intent or a local-only message
/// (B8).
fn sync_folders(
    conn: &mut rusqlite::Connection,
    account_id: &str,
    folders: &[ferryx_mail_core::folder_normalize::FolderMetadata],
) -> Result<std::collections::HashSet<String>> {
    let db_key = conn.path().unwrap_or_default().to_string();
    let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let existing = existing_folders(&transaction, account_id)?;
    let mut visible_paths = std::collections::HashSet::new();
    for metadata in folders
        .iter()
        .filter(|metadata| is_visible_folder(metadata))
    {
        visible_paths.insert(metadata.raw_path.clone());
        let folder_type = folder_type_to_string(&classify_folder(metadata));
        if let Some(existing_id) = existing.get(&metadata.raw_path) {
            transaction.execute(
                "UPDATE folders SET name = ?1, folder_type = ?2 WHERE id = ?3 AND account_id = ?4",
                params![metadata.display_name, folder_type, existing_id, account_id],
            )?;
        } else {
            transaction.execute(
                "INSERT INTO folders (id, account_id, name, path, folder_type, unread_count, total_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0, 0)",
                params![
                    Uuid::new_v4().to_string(),
                    account_id,
                    metadata.display_name,
                    metadata.raw_path,
                    folder_type
                ],
            )?;
        }
    }
    let missing: std::collections::HashSet<String> = existing
        .keys()
        .filter(|path| !visible_paths.contains(*path))
        .cloned()
        .collect();
    let suspicious = list_looks_truncated(&visible_paths, existing.len(), missing.len());
    let mut deletable = Vec::new();
    {
        let mut misses = FOLDER_LIST_MISSES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        misses.retain(|(db, account, path), _| {
            !(db == &db_key && account == account_id && visible_paths.contains(path))
        });
        if suspicious {
            if !missing.is_empty() {
                log::warn!(
                    "[mail-ffi] LIST for {account_id} looks truncated ({} visible, {} of {} known folders missing); no folder is removed",
                    visible_paths.len(),
                    missing.len(),
                    existing.len()
                );
            }
        } else {
            for path in &missing {
                let key = (db_key.clone(), account_id.to_string(), path.clone());
                let count = misses.entry(key).or_insert(0);
                *count += 1;
                if *count >= FOLDER_MISSING_LISTS_BEFORE_DELETE {
                    deletable.push(path.clone());
                }
            }
        }
    }
    let mut deleted = Vec::new();
    for stale_path in deletable {
        if folder_holds_local_state(&transaction, account_id, &stale_path)? {
            log::info!("[mail-ffi] {account_id} folder {stale_path} is gone from LIST but holds local-only state; kept");
            continue;
        }
        transaction.execute(
            "DELETE FROM folders WHERE account_id = ?1 AND path = ?2",
            params![account_id, stale_path],
        )?;
        deleted.push(stale_path);
    }
    transaction.commit()?;
    if !deleted.is_empty() {
        let mut misses = FOLDER_LIST_MISSES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for path in &deleted {
            misses.remove(&(db_key.clone(), account_id.to_string(), path.clone()));
        }
    }
    Ok(missing)
}

/// A LIST that drops every folder, drops INBOX (which RFC 3501 requires every
/// server to list) or drops half of a non-trivial folder set at once is far
/// more likely a truncated or broken response than a real reorganisation.
fn list_looks_truncated(
    visible: &std::collections::HashSet<String>,
    known: usize,
    missing: usize,
) -> bool {
    visible.is_empty()
        || !visible
            .iter()
            .any(|path| path.eq_ignore_ascii_case("INBOX"))
        || (known >= 4 && missing * 2 > known)
}

/// Whether deleting `path` would lose something the server does not have: an
/// undelivered intent naming it, or a message with no server copy (uid <= 0:
/// local-only rows and the placeholder a pending move parks on a message).
fn folder_holds_local_state(
    conn: &rusqlite::Connection,
    account_id: &str,
    path: &str,
) -> Result<bool> {
    if ferryx_mail_core::services::offline_queue::has_live_mail_mutation_for_folder(
        conn, account_id, path,
    )? {
        return Ok(true);
    }
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM emails e JOIN folders f ON f.id = e.folder_id
           WHERE f.account_id = ?1 AND f.path = ?2 AND e.uid <= 0)",
        params![account_id, path],
        |row| row.get(0),
    )?)
}

fn existing_folders(
    conn: &rusqlite::Connection,
    account_id: &str,
) -> Result<HashMap<String, String>> {
    let mut stmt = conn.prepare("SELECT id, path FROM folders WHERE account_id = ?1")?;
    let rows = stmt.query_map([account_id], |row| {
        Ok((row.get::<_, String>(1)?, row.get::<_, String>(0)?))
    })?;
    Ok(rows.filter_map(std::result::Result::ok).collect())
}

fn sync_targets(conn: &rusqlite::Connection, account_id: &str) -> Result<Vec<FolderSyncTarget>> {
    let mut stmt = conn.prepare(
        "SELECT id, path, folder_type, last_synced_uid, uid_validity FROM folders
         WHERE account_id = ?1 AND folder_type IN ('inbox', 'sent', 'drafts', 'archive', 'custom', 'spam', 'trash')",
    )?;
    let rows = stmt.query_map([account_id], |row| {
        let last_uid: i64 = row.get(3)?;
        let uid_validity: i64 = row.get(4)?;
        Ok(FolderSyncTarget {
            id: row.get(0)?,
            path: row.get(1)?,
            folder_type: row.get(2)?,
            last_synced_uid: u32::try_from(last_uid).unwrap_or(0),
            uid_validity: u32::try_from(uid_validity).unwrap_or(0),
        })
    })?;
    Ok(rows.filter_map(std::result::Result::ok).collect())
}

/// Drops arrivals of muted threads. A mute is stored under the Message-ID of whichever thread
/// message was open, so the whole thread is matched. A lookup failure keeps the arrival.
fn without_muted(
    conn: &rusqlite::Connection,
    account_id: &str,
    mut arrivals: Vec<NewMailArrival>,
) -> Vec<NewMailArrival> {
    if arrivals.is_empty() {
        return arrivals;
    }
    let muted_ids: std::collections::HashSet<String> = match conn
        .prepare_cached("SELECT thread_id FROM muted_threads WHERE account_id = ?1")
        .and_then(|mut stmt| {
            stmt.query_map([account_id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<std::collections::HashSet<String>>>()
        }) {
        Ok(ids) => ids,
        Err(_) => return arrivals,
    };
    if muted_ids.is_empty() {
        return arrivals;
    }
    let mut thread_cache: std::collections::HashMap<String, bool> =
        std::collections::HashMap::new();
    arrivals.retain(|arrival| {
        if muted_ids.contains(&arrival.message_id) {
            return false;
        }
        if let Some(&is_muted) = thread_cache.get(&arrival.message_id) {
            return !is_muted;
        }
        let thread = ferryx_mail_core::services::email::list_thread_emails(
            conn,
            account_id,
            &arrival.message_id,
        )
        .unwrap_or_default();
        let is_muted = thread
            .iter()
            .any(|email| muted_ids.contains(&email.message_id));
        thread_cache.insert(arrival.message_id.clone(), is_muted);
        for email in &thread {
            if !email.message_id.is_empty() {
                thread_cache.insert(email.message_id.clone(), is_muted);
            }
        }
        !is_muted
    });
    arrivals
}

/// Every locally known Message-ID of the account's muted threads, for code that sees only one
/// message's headers (the iOS notification extension).
pub fn muted_message_ids(conn: &rusqlite::Connection, account_id: &str) -> Result<Vec<String>> {
    let mut statement =
        conn.prepare("SELECT thread_id FROM muted_threads WHERE account_id = ?1")?;
    let muted = statement
        .query_map([account_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut ids = std::collections::BTreeSet::new();
    for thread in muted {
        for email in
            ferryx_mail_core::services::email::list_thread_emails(conn, account_id, &thread)?
        {
            ids.insert(email.message_id);
        }
        ids.insert(thread);
    }
    ids.remove("");
    Ok(ids.into_iter().collect())
}

fn should_emit_new_mail(folder_type: &str, inserted: usize) -> bool {
    folder_type == "inbox" && inserted > 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountRunStatus {
    Complete,
    Partial,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRunOutcome {
    pub account_id: String,
    pub status: AccountRunStatus,
    pub inserted: usize,
    pub folders_synced: usize,
    pub folders_remaining: usize,
    pub error: Option<String>,
    /// What this pass stored that is worth a notification.
    pub arrivals: Vec<NewMailArrival>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunOnceReport {
    pub accounts: Vec<AccountRunOutcome>,
}

/// Receive-only bounded sync pass for `host::run_once`.
///
/// Syncs Inbox first, then never-synced folders, then the rest, while `deadline` has time
/// left. Bypasses `flush_pending_mail`, `calendar_replay::flush`, and
/// `flush_outbox_for_account`.
pub(crate) async fn run_once_receive_only(
    ctx: Arc<AppCtx>,
    deadline: std::time::Instant,
    accounts: &[String],
) -> RunOnceReport {
    let mut outcomes = Vec::with_capacity(accounts.len());
    for account_id in accounts {
        let mut outcome = AccountRunOutcome {
            account_id: account_id.clone(),
            status: AccountRunStatus::Partial,
            inserted: 0,
            folders_synced: 0,
            folders_remaining: 0,
            error: None,
            arrivals: Vec::new(),
        };
        if std::time::Instant::now() >= deadline {
            outcomes.push(outcome);
            continue;
        }
        crate::ffi::emit_event("sync", account_id, "started", "");
        match sync_account_receive_only_pass(Arc::clone(&ctx), deadline, &mut outcome).await {
            Ok(()) => {
                outcome.status = AccountRunStatus::Complete;
                record_checked(&ctx, account_id).await;
                crate::ffi::emit_event("sync", account_id, "finished", "");
                crate::ffi::emit_connection_event(account_id, true);
            }
            // Running out of time is not a failure: the next pass continues from the
            // stored cursors.
            Err(_) if std::time::Instant::now() >= deadline => {
                crate::ffi::emit_event("sync", account_id, "finished", "");
            }
            Err(error) => {
                outcome.status = AccountRunStatus::Failed;
                crate::ffi::emit_event("sync", account_id, "error", &error.to_string());
                if is_connection_error(&error) {
                    crate::ffi::emit_connection_event(account_id, false);
                }
                if is_auth_error(&error) && !matches!(error, MailFfiError::OAuth2Refresh(_)) {
                    crate::ffi::emit_reauth_event(account_id, "unknown", &error.to_string());
                }
                outcome.error = Some(error.to_string());
            }
        }
        if outcome.inserted > 0 {
            let unread_ctx = Arc::clone(&ctx);
            let _ = tokio::task::spawn_blocking(move || {
                crate::ffi::emit_unread_changed_for_ctx(&unread_ctx);
            })
            .await;
        }
        outcomes.push(outcome);
    }
    RunOnceReport { accounts: outcomes }
}

/// Runs `work` only while `deadline` has not passed, and abandons it when it does. Used for
/// network and permit waits only: a store write that has started is always awaited, so a
/// committed arrival never loses its event.
async fn before<T>(
    deadline: std::time::Instant,
    work: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let expired = || MailFfiError::Internal("run_once deadline reached".into());
    if std::time::Instant::now() >= deadline {
        return Err(expired());
    }
    tokio::time::timeout_at(deadline.into(), work)
        .await
        .unwrap_or_else(|_| Err(expired()))
}

async fn sync_account_receive_only_pass(
    ctx: Arc<AppCtx>,
    deadline: std::time::Instant,
    outcome: &mut AccountRunOutcome,
) -> Result<()> {
    let _account_permit = before(deadline, async {
        Arc::clone(&ACCOUNT_SYNC_SEMAPHORE)
            .acquire_owned()
            .await
            .map_err(|_| MailFfiError::Internal("account sync semaphore closed".into()))
    })
    .await?;
    let account_id = outcome.account_id.clone();

    let auth_ctx = Arc::clone(&ctx);
    let auth_account_id = account_id.clone();
    let resolved = before(
        deadline,
        spawn_blocking_result("auth", move || {
            resolve_account_auth_pooled(&auth_ctx.pool, &auth_ctx.credential_key, &auth_account_id)
        }),
    )
    .await?;

    let (folder_metadata, resolved, folder_ids) = before(
        deadline,
        list_remote_folders(Arc::clone(&ctx), resolved, Some(deadline)),
    )
    .await?;
    let folder_ids = folder_ids.map(Arc::new);
    let mut folders =
        store_folder_list(Arc::clone(&ctx), account_id.clone(), folder_metadata).await?;
    // Inbox first; then folders an earlier, cut-short pass never reached.
    folders.sort_by_key(|folder| {
        if folder.folder_type.eq_ignore_ascii_case("inbox") {
            0
        } else if folder.uid_validity == 0 {
            1
        } else {
            2
        }
    });
    outcome.folders_remaining = folders.len();

    for folder in folders {
        let connect_ctx = Arc::clone(&ctx);
        let connect = move |auth: &AccountAuth| {
            let mut auth_copy = auth.clone();
            ferryx_mail_core::imap_client::with_socket_deadline(Some(deadline), || {
                connect_mailbox_with_retry_pooled(
                    &connect_ctx.pool,
                    &connect_ctx.credential_key,
                    &mut auth_copy,
                )
            })
        };
        sync_folder_until(
            &ctx,
            deadline,
            &resolved,
            folder,
            folder_ids.clone(),
            connect,
            outcome,
        )
        .await?;
    }
    Ok(())
}

/// Syncs a folder to the end while `deadline` has time left. A first listing arrives in parts,
/// each stored and announced before the next is asked for; the folder counts as synced only
/// after the last one.
async fn sync_folder_until<B, F>(
    ctx: &Arc<AppCtx>,
    deadline: std::time::Instant,
    resolved: &AccountAuth,
    folder: FolderSyncTarget,
    folder_ids: Option<Arc<std::collections::HashMap<String, String>>>,
    connect: F,
    outcome: &mut AccountRunOutcome,
) -> Result<()>
where
    B: Into<Box<dyn MailboxBackend>>,
    F: Fn(&AccountAuth) -> Result<B> + Clone + Send + 'static,
{
    let mut unfinished = Some(folder);
    while let Some(folder) = unfinished {
        let fetch = fetch_folder(
            Arc::clone(ctx),
            resolved.clone(),
            folder,
            folder_ids.clone(),
            connect.clone(),
        );
        let fetched = before(deadline, fetch).await?;
        let (folder, inserted, arrivals) = store_folder(Arc::clone(ctx), fetched).await?;
        outcome.inserted += inserted;
        if should_emit_new_mail(&folder.folder_type, inserted) {
            let mute_ctx = Arc::clone(ctx);
            let mute_account = outcome.account_id.clone();
            let candidates = arrivals.clone();
            let audible = spawn_blocking_result("mute filter", move || {
                let conn = mute_ctx
                    .pool
                    .get()
                    .map_err(|error| MailFfiError::Pool(error.to_string()))?;
                Ok(without_muted(&conn, &mute_account, candidates))
            })
            .await?;
            outcome.arrivals.extend(audible);
        }
        emit_arrivals(ctx, &outcome.account_id, &folder, inserted, arrivals).await;
        unfinished = unfinished_listing(Arc::clone(ctx), folder).await?;
    }
    outcome.folders_synced += 1;
    outcome.folders_remaining -= 1;
    Ok(())
}

/// Syncs a folder once, or one part of its first listing.
async fn sync_folder(
    ctx: Arc<AppCtx>,
    resolved: AccountAuth,
    folder: FolderSyncTarget,
    folder_ids: Option<Arc<std::collections::HashMap<String, String>>>,
) -> Result<(FolderSyncTarget, usize, Vec<NewMailArrival>)> {
    let connect_ctx = Arc::clone(&ctx);
    let fetched = fetch_folder(
        Arc::clone(&ctx),
        resolved,
        folder,
        folder_ids,
        move |auth| {
            let mut auth_copy = auth.clone();
            connect_mailbox_with_retry_pooled(
                &connect_ctx.pool,
                &connect_ctx.credential_key,
                &mut auth_copy,
            )
        },
    )
    .await?;
    store_folder(ctx, fetched).await
}

/// The folder to list again when only a part of its first listing is stored.
async fn unfinished_listing(
    ctx: Arc<AppCtx>,
    folder: FolderSyncTarget,
) -> Result<Option<FolderSyncTarget>> {
    spawn_blocking_result("listing progress", move || {
        let conn = ctx
            .pool
            .get()
            .map_err(|error| MailFfiError::Pool(error.to_string()))?;
        let state = store::sync_state(&conn, &folder.id)?;
        if state.as_deref().and_then(store::partial_listing).is_none() {
            return Ok(None);
        }
        let (uid_validity, last_synced_uid) = conn.query_row(
            "SELECT uid_validity, last_synced_uid FROM folders WHERE id = ?1",
            [&folder.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(Some(FolderSyncTarget {
            uid_validity,
            last_synced_uid,
            ..folder
        }))
    })
    .await
}

async fn sync_folder_with_connector<B, F>(
    ctx: Arc<AppCtx>,
    resolved: AccountAuth,
    folder: FolderSyncTarget,
    connect: F,
) -> Result<(FolderSyncTarget, usize, Vec<NewMailArrival>)>
where
    B: Into<Box<dyn MailboxBackend>>,
    F: FnOnce(&AccountAuth) -> Result<B> + Send + 'static,
{
    let fetched = fetch_folder(Arc::clone(&ctx), resolved, folder, None, connect).await?;
    store_folder(ctx, fetched).await
}

/// One folder's server snapshot, not yet written to the store.
struct FetchedFolder {
    result: FolderFetchResult,
    account_id: String,
    backfill_wake: Option<Arc<tokio::sync::Notify>>,
    /// Held until the snapshot is stored.
    _permit: tokio::sync::OwnedSemaphorePermit,
}

/// The network half of a folder sync. It writes nothing, so it can be abandoned.
async fn fetch_folder<B, F>(
    ctx: Arc<AppCtx>,
    resolved: AccountAuth,
    folder: FolderSyncTarget,
    folder_ids: Option<Arc<std::collections::HashMap<String, String>>>,
    connect: F,
) -> Result<FetchedFolder>
where
    B: Into<Box<dyn MailboxBackend>>,
    F: FnOnce(&AccountAuth) -> Result<B> + Send + 'static,
{
    let folder_permit = Arc::clone(&FOLDER_SYNC_SEMAPHORE)
        .acquire_owned()
        .await
        .map_err(|_| MailFfiError::Internal("folder sync semaphore closed".into()))?;
    let account_id = resolved.account.id.clone();
    let backfill_wake = crate::state::registry().backfill_wake(&account_id);
    let fetched_folder = folder.clone();
    let history_pool = ctx.pool.clone();
    let fetched = spawn_blocking_result("message fetch", move || {
        let conn = history_pool
            .get()
            .map_err(|error| MailFfiError::Pool(error.to_string()))?;
        let db_key = conn.path().unwrap_or_default().to_string();
        let (oldest_uid, history_exhausted): (Option<u32>, bool) = conn
            .query_row(
                "SELECT (SELECT MIN(uid) FROM emails WHERE account_id=?1 AND folder_id=?2 AND uid>0), \
                        COALESCE(history_exhausted, 0) \
                 FROM folders WHERE id=?2 AND account_id=?1",
                params![resolved.account.id, fetched_folder.id],
                |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0)),
            )
            .unwrap_or((None, false));
        let flag_selection = reconciliation::select(&conn, &fetched_folder)?;
        let cursor = store::load_cursor(&conn, &fetched_folder.id)?;
        drop(conn);
        let mut client: Box<dyn MailboxBackend> = connect(&resolved)?.into();
        if let Some(ids) = folder_ids.as_deref() {
            client.seed_folder_ids(ids);
        }
        if !client.lists_by_uid() {
            let fetched = fetch_by_cursor(client.as_mut(), fetched_folder, cursor);
            safe_logout(client);
            return fetched;
        }
        let status_key = (
            db_key,
            resolved.account.id.clone(),
            fetched_folder.id.clone(),
        );
        let status_probe = client.folder_status(&fetched_folder.path)?;
        if let Some(status) = status_probe {
            // Only short-circuit when the server reports CONDSTORE HIGHESTMODSEQ so
            // remote flag changes are never missed, the folder is already bootstrapped,
            // and no older history backfill remains pending.
            if status.highest_modseq.is_some()
                && fetched_folder.uid_validity != 0
                && status.uid_validity == fetched_folder.uid_validity
                && (history_exhausted || oldest_uid.is_none_or(|uid| uid <= 1))
            {
                let cached = FOLDER_STATUS_CACHE
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .get(&status_key)
                    .copied();
                if cached == Some(status) {
                    safe_logout(client);
                    return Ok(FolderFetchResult {
                        folder: fetched_folder,
                        envelopes: Vec::new(),
                        server_uid_validity: status.uid_validity,
                        reconciliation: Vec::new(),
                        reconciliation_exists: status.messages,
                        flag_snapshot: None,
                        cursor: None,
                        history_exhausted_now: false,
                        folder_status: Some(status),
                        unchanged: true,
                    });
                }
            }
        }
        let initial_since_uid = if fetched_folder.uid_validity == 0 {
            0
        } else {
            fetched_folder.last_synced_uid
        };
        let first = client.list_messages(
            &fetched_folder.path,
            ListRequest::range(ListRange::After(initial_since_uid)),
        )?;
        let (mut envelopes, server_uid_validity) = (first.messages, first.epoch);
        let reset_required = fetched_folder.uid_validity != 0
            && server_uid_validity != 0
            && server_uid_validity != fetched_folder.uid_validity;
        if reset_required {
            envelopes = client
                .list_messages(
                    &fetched_folder.path,
                    ListRequest::range(ListRange::After(0)),
                )?
                .messages;
        }
        // Revisit a bounded recent window even when there are no new UIDs.
        let recent =
            client.list_messages(&fetched_folder.path, ListRequest::range(ListRange::Recent))?;
        let (reconciliation, reconciliation_epoch, reconciliation_exists) =
            (recent.messages, recent.epoch, recent.exists);
        if reconciliation_epoch != server_uid_validity {
            return Err(MailFfiError::Internal(
                "mailbox epoch changed during reconciliation".into(),
            ));
        }
        let mut history_exhausted_now = false;
        if !reset_required && fetched_folder.uid_validity != 0 && !history_exhausted {
            if let Some(oldest_uid) = oldest_uid.filter(|uid| *uid > 1) {
                let older = client.list_messages(
                    &fetched_folder.path,
                    ListRequest::range(ListRange::Before(oldest_uid)),
                )?;
                let (history, history_epoch) = (older.messages, older.epoch);
                if history_epoch != server_uid_validity {
                    safe_logout(client);
                    return Err(MailFfiError::Internal(
                        "mailbox epoch changed during history fetch".into(),
                    ));
                }
                if history.is_empty() {
                    history_exhausted_now = true;
                }
                envelopes.extend(history);
            }
        }
        let flag_snapshot =
            if !reset_required && fetched_folder.uid_validity != 0 && client.capabilities().flags {
                Some(reconciliation::fetch(
                    client.as_mut(),
                    &fetched_folder,
                    server_uid_validity,
                    flag_selection,
                ))
            } else {
                None
            };
        let verified_status = status_probe.filter(|status| {
            status.highest_modseq.is_some()
                && status.uid_validity == server_uid_validity
                && status.messages == reconciliation_exists
                && envelopes.iter().all(|env| env.uid < status.uid_next)
        });
        safe_logout(client);
        Ok(FolderFetchResult {
            folder: fetched_folder,
            envelopes,
            server_uid_validity,
            reconciliation,
            reconciliation_exists,
            flag_snapshot: flag_snapshot.transpose()?,
            cursor: None,
            history_exhausted_now,
            folder_status: verified_status,
            unchanged: false,
        })
    })
    .await?;

    Ok(FetchedFolder {
        result: fetched,
        account_id,
        backfill_wake,
        _permit: folder_permit,
    })
}

async fn store_folder(
    ctx: Arc<AppCtx>,
    fetched: FetchedFolder,
) -> Result<(FolderSyncTarget, usize, Vec<NewMailArrival>)> {
    let FetchedFolder {
        result: fetched,
        account_id,
        backfill_wake,
        _permit,
    } = fetched;
    let result_folder = fetched.folder.clone();
    if fetched.unchanged {
        return Ok((result_folder, 0, Vec::new()));
    }
    let history_exhausted_now = fetched.history_exhausted_now;
    let folder_id_for_exhausted = fetched.folder.id.clone();
    let folder_status = fetched.folder_status;
    let (inserted, arrivals) = spawn_blocking_result("message batch write", move || {
        let mut conn = ctx
            .pool
            .get()
            .map_err(|e| MailFfiError::Pool(e.to_string()))?;
        let db_key = conn.path().unwrap_or_default().to_string();
        let outcome = sync_envelopes_with_cursor(
            &mut conn,
            &account_id,
            &fetched.folder,
            &fetched.envelopes,
            fetched.server_uid_validity,
            fetched
                .cursor
                .is_none()
                .then_some(fetched.reconciliation.as_slice()),
            fetched.flag_snapshot.as_ref(),
            Some(fetched.reconciliation_exists),
            fetched.cursor.as_ref(),
        )?;
        if history_exhausted_now {
            let _ = conn.execute(
                "UPDATE folders SET history_exhausted = 1 WHERE id = ?1",
                [&folder_id_for_exhausted],
            );
        }
        if fetched.cursor.is_none() {
            if let Some(status) = folder_status {
                FOLDER_STATUS_CACHE
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert((db_key, account_id, fetched.folder.id.clone()), status);
            }
        }
        Ok(outcome)
    })
    .await?;
    if inserted > 0 {
        if let Some(wake) = backfill_wake {
            wake.notify_one();
        }
    }
    Ok((result_folder, inserted, arrivals))
}

/// One message a pass stored that is worth announcing: unread Inbox mail that the rules and the
/// Gatekeeper let through, outside a baseline rebuild.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMailArrival {
    pub email_id: String,
    /// The `Message-ID` header, or `email_id` when the message has none.
    pub message_id: String,
    pub sender: String,
    pub subject: String,
    /// The Smart Inbox category stored with the message.
    pub category: String,
    pub cursor: u64,
    pub epoch: u64,
    /// The latest moment, in Unix ms, the message can have entered the Inbox: IMAP INTERNALDATE
    /// (rounded up, it has whole seconds), else when this device first stored it.
    pub arrived_at_ms: i64,
}

/// [`NewMailArrival::arrived_at_ms`] from a message's INTERNALDATE and the time it was stored.
fn arrived_at_ms(internal_date: Option<i64>, first_seen_ms: i64) -> i64 {
    internal_date.map_or(first_seen_ms, |date| date.saturating_add(999))
}

#[cfg(test)]
fn sync_envelopes_into_cache(
    conn: &mut rusqlite::Connection,
    account_id: &str,
    folder: &FolderSyncTarget,
    envelopes: &[ImapEnvelope],
    server_uid_validity: u32,
) -> Result<(usize, Vec<NewMailArrival>)> {
    sync_envelopes_with_reconciliation(
        conn,
        account_id,
        folder,
        envelopes,
        server_uid_validity,
        None,
    )
}

#[cfg(test)]
fn sync_envelopes_with_reconciliation(
    conn: &mut rusqlite::Connection,
    account_id: &str,
    folder: &FolderSyncTarget,
    envelopes: &[ImapEnvelope],
    server_uid_validity: u32,
    reconciliation: Option<&[ImapEnvelope]>,
) -> Result<(usize, Vec<NewMailArrival>)> {
    // Fixtures hand over the whole mailbox as the page.
    let exists = reconciliation.map(|page| u32::try_from(page.len()).unwrap_or(u32::MAX));
    sync_envelopes_with_snapshots(
        conn,
        account_id,
        folder,
        envelopes,
        server_uid_validity,
        reconciliation,
        None,
        exists,
    )
}

#[cfg(test)]
fn sync_envelopes_with_snapshots(
    conn: &mut rusqlite::Connection,
    account_id: &str,
    folder: &FolderSyncTarget,
    envelopes: &[ImapEnvelope],
    server_uid_validity: u32,
    reconciliation: Option<&[ImapEnvelope]>,
    flag_snapshot: Option<&reconciliation::Snapshot>,
    mailbox_exists: Option<u32>,
) -> Result<(usize, Vec<NewMailArrival>)> {
    sync_envelopes_with_cursor(
        conn,
        account_id,
        folder,
        envelopes,
        server_uid_validity,
        reconciliation,
        flag_snapshot,
        mailbox_exists,
        None,
    )
}

/// Writes one folder snapshot, its removals and its cursor in one transaction.
#[allow(clippy::too_many_arguments)]
fn sync_envelopes_with_cursor(
    conn: &mut rusqlite::Connection,
    account_id: &str,
    folder: &FolderSyncTarget,
    envelopes: &[ImapEnvelope],
    server_uid_validity: u32,
    reconciliation: Option<&[ImapEnvelope]>,
    flag_snapshot: Option<&reconciliation::Snapshot>,
    mailbox_exists: Option<u32>,
    cursor: Option<&CursorUpdate>,
) -> Result<(usize, Vec<NewMailArrival>)> {
    let rebuilding_baseline = folder.uid_validity == 0
        || (server_uid_validity != 0 && server_uid_validity != folder.uid_validity)
        // A later part of the first listing is still the baseline.
        || cursor
            .and_then(|cursor| cursor.from.as_deref())
            .is_some_and(|from| store::partial_listing(from).is_some());
    let baseline_end =
        rebuilding_baseline.then(|| cursor.map_or(i64::MAX, |cursor| cursor.started_ms));
    let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // A fetch owns the epoch it started from, not whichever epoch is current
    // when its blocking network operation eventually finishes.
    let (current_epoch, current_cursor): (u32, u32) = transaction.query_row(
        "SELECT uid_validity, last_synced_uid FROM folders WHERE id = ?1 AND account_id = ?2",
        params![folder.id, account_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if current_epoch != folder.uid_validity {
        return Err(MailFfiError::Internal("stale mailbox epoch".into()));
    }
    let mut current_folder = folder.clone();
    current_folder.last_synced_uid = current_cursor;
    let flags_current = flag_snapshot
        .map(|snapshot| reconciliation::is_current(&transaction, folder, snapshot))
        .transpose()?
        .unwrap_or(true);
    let reconciliation =
        reconciliation.filter(|_| current_cursor <= folder.last_synced_uid && flags_current);
    // Both pages describe the same pre-rule server state. Merge their identities
    // before applying rules so no later pass can undo a rule or resurrect a row.
    let mut merged = envelopes.to_vec();
    if let Some(cursor) = cursor {
        if folder.uid_validity != 0
            && server_uid_validity != 0
            && server_uid_validity != folder.uid_validity
        {
            store::reset_folder(&transaction, &folder.id)?;
        }
        store::save_cursor(
            &transaction,
            &folder.id,
            cursor.from.as_deref(),
            cursor.to.as_deref(),
        )?;
        store::remove_messages(&transaction, &folder.id, &cursor.removed)?;
        store::assign_uids(&transaction, &folder.id, &mut merged)?;
    }
    let mut seen: std::collections::HashSet<_> = merged.iter().map(|env| env.uid).collect();
    if let Some(snapshot) = reconciliation {
        merged.extend(snapshot.iter().filter(|env| seen.insert(env.uid)).cloned());
    }
    if !flags_current {
        let existing = existing_uids(&transaction, &folder.id, &merged)?;
        merged.retain(|env| !existing.contains(&env.uid));
    }
    let mut pending_uids = ferryx_mail_core::services::offline_queue::pending_mail_mutation_uids(
        &transaction,
        account_id,
        &current_folder.path,
    )?;
    let (inserted, arrivals, pending_screened) = insert_envelopes_with_arrivals_inner(
        &transaction,
        account_id,
        &current_folder,
        &merged,
        server_uid_validity,
        baseline_end,
        Some(&pending_uids),
        false,
    )?;
    if inserted > 0 && (reconciliation.is_some() || flag_snapshot.is_some()) {
        // Incoming mail rules may have queued new mutations on freshly inserted UIDs.
        pending_uids = ferryx_mail_core::services::offline_queue::pending_mail_mutation_uids(
            &transaction,
            account_id,
            &current_folder.path,
        )?;
    }
    if let Some(snapshot) = reconciliation {
        // The newest page covers the entire mailbox only when the mailbox's
        // EXISTS (from the same SELECT) fits in one page and the page holds
        // every message. Otherwise it only proves membership at or above its
        // minimum UID (B7): a short page alone may just be missing messages.
        let lower = if covers_whole_mailbox(snapshot.len(), mailbox_exists) {
            1
        } else {
            snapshot.iter().map(|env| env.uid).min().unwrap_or(u32::MAX)
        };
        let present: std::collections::HashSet<_> = snapshot.iter().map(|env| env.uid).collect();
        let candidates = {
            let mut statement = transaction.prepare(
                "SELECT uid FROM emails WHERE account_id=?1 AND folder_id=?2 AND uid>=?3 ORDER BY uid LIMIT 500",
            )?;
            let rows = statement.query_map(params![account_id, folder.id, lower], |row| {
                row.get::<_, u32>(0)
            })?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        for uid in candidates {
            if !present.contains(&uid) && !pending_uids.contains(&uid) {
                transaction.execute(
                    "DELETE FROM emails WHERE account_id=?1 AND folder_id=?2 AND uid=?3",
                    params![account_id, folder.id, uid],
                )?;
            }
        }
    }
    if let Some(snapshot) = flag_snapshot {
        reconciliation::apply_with_options(
            &transaction,
            folder,
            snapshot,
            Some(&pending_uids),
            false,
        )?;
    }
    // Recompute folder total & unread counts once at transaction end (covered by idx_emails_folder_read).
    transaction.execute(
        "UPDATE folders SET total_count=(SELECT count(*) FROM emails WHERE folder_id=?1),
         unread_count=(SELECT count(*) FROM emails WHERE folder_id=?1 AND is_read=0) WHERE id=?1",
        [&folder.id],
    )?;
    let pending_count = if !pending_screened.is_empty() {
        crate::ffi::gatekeeper_api::pending_count_for_account(&transaction, account_id)
    } else {
        0
    };
    transaction.commit()?;
    if !rebuilding_baseline {
        for screened in pending_screened {
            crate::ffi::emit_gatekeeper_pending_event(
                account_id,
                &screened.sender_email,
                screened.sender_name.as_deref(),
                &screened.email_id,
                &screened.subject,
                pending_count,
            );
        }
    }
    let arrivals = arrivals
        .into_iter()
        .filter(|arrival| arrival.cursor > u64::from(current_cursor))
        .collect();
    Ok((inserted, arrivals))
}

fn covers_whole_mailbox(page_len: usize, mailbox_exists: Option<u32>) -> bool {
    match mailbox_exists {
        Some(exists) => {
            exists <= RECONCILIATION_PAGE
                && usize::try_from(exists).is_ok_and(|exists| exists == page_len)
        }
        None => false,
    }
}

#[cfg(test)]
fn insert_envelopes(
    conn: &rusqlite::Connection,
    account_id: &str,
    folder: &FolderSyncTarget,
    envelopes: &[ImapEnvelope],
    server_uid_validity: u32,
) -> Result<usize> {
    insert_envelopes_with_arrivals(conn, account_id, folder, envelopes, server_uid_validity)
        .map(|(inserted, _)| inserted)
}

struct GatekeeperPendingArrival {
    sender_email: String,
    sender_name: Option<String>,
    email_id: String,
    subject: String,
}

fn insert_envelopes_with_arrivals(
    conn: &rusqlite::Connection,
    account_id: &str,
    folder: &FolderSyncTarget,
    envelopes: &[ImapEnvelope],
    server_uid_validity: u32,
) -> Result<(usize, Vec<NewMailArrival>)> {
    let rebuilding_baseline = folder.uid_validity == 0
        || (server_uid_validity != 0 && server_uid_validity != folder.uid_validity);
    let (inserted, arrivals, _) = insert_envelopes_with_arrivals_inner(
        conn,
        account_id,
        folder,
        envelopes,
        server_uid_validity,
        // Reports the rebuild's mail too.
        rebuilding_baseline.then_some(0),
        None,
        true,
    )?;
    Ok((inserted, arrivals))
}

/// Whether the server received the message before `end_ms`. Its date has whole seconds, so one
/// from that very second counts as received later.
fn received_before(envelope: &ImapEnvelope, end_ms: i64) -> bool {
    chrono::DateTime::parse_from_rfc2822(&envelope.date)
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(&envelope.date))
        .map_or(true, |date| {
            date.timestamp_millis().saturating_add(999) < end_ms
        })
}

/// `baseline_end` is set while the folder's first listing or a rebuild is stored: mail received
/// before it is history, which no rule acts on and nothing announces.
#[allow(clippy::too_many_arguments)]
fn insert_envelopes_with_arrivals_inner(
    conn: &rusqlite::Connection,
    account_id: &str,
    folder: &FolderSyncTarget,
    envelopes: &[ImapEnvelope],
    server_uid_validity: u32,
    baseline_end: Option<i64>,
    preloaded_pending_uids: Option<&std::collections::HashSet<u32>>,
    update_counts: bool,
) -> Result<(usize, Vec<NewMailArrival>, Vec<GatekeeperPendingArrival>)> {
    let rebuilding_baseline = baseline_end.is_some();
    let reset_required = folder.uid_validity != 0
        && server_uid_validity != 0
        && server_uid_validity != folder.uid_validity;

    if reset_required {
        conn.execute(
            "DELETE FROM emails WHERE folder_id = ?1 AND uid > 0",
            [&folder.id],
        )?;
    }

    let existing_uids = existing_uids(conn, &folder.id, envelopes)?;
    let owned_pending_uids;
    let pending_uids = match preloaded_pending_uids {
        Some(set) => set,
        None => {
            owned_pending_uids =
                ferryx_mail_core::services::offline_queue::pending_mail_mutation_uids(
                    conn,
                    account_id,
                    &folder.path,
                )?;
            &owned_pending_uids
        }
    };
    let effective_uid_validity = if server_uid_validity == 0 {
        folder.uid_validity
    } else {
        server_uid_validity
    };
    // Rule-generated outbox rows must capture the epoch of this fetched page.
    // Reset history_exhausted whenever UIDVALIDITY changes so history is re-scanned.
    conn.execute(
        "UPDATE folders SET uid_validity=?1, \
         history_exhausted = CASE WHEN uid_validity != 0 AND uid_validity != ?1 THEN 0 ELSE COALESCE(history_exhausted, 0) END \
         WHERE id=?2",
        params![effective_uid_validity, folder.id],
    )?;
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mut inserted = 0usize;
    let mut arrivals = Vec::new();
    let mut gatekeeper_pending = Vec::new();
    let is_inbox_folder = folder.folder_type.eq_ignore_ascii_case("inbox");
    let is_sent_folder = folder.folder_type.eq_ignore_ascii_case("sent");
    let mut max_uid = if reset_required {
        0
    } else {
        folder.last_synced_uid
    };
    let enabled_rules = if reset_required || envelopes.is_empty() {
        Vec::new()
    } else {
        crate::ffi::organize_api::load_enabled_rules(conn, account_id)?
    };
    for env in envelopes {
        if env.uid > max_uid {
            max_uid = env.uid;
        }
        if pending_uids.contains(&env.uid) {
            // What the server holds now is read again once the change is settled.
            store::request_reread(conn, account_id, &folder.path, env.uid.into(), None)?;
            continue;
        }
        if existing_uids.contains(&env.uid) {
            conn.execute(
                "UPDATE emails SET is_read = ?1, is_starred = ?2
                 WHERE folder_id = ?3 AND uid = ?4 AND (is_read != ?1 OR is_starred != ?2)",
                params![
                    env.flags.iter().any(|flag| flag.contains("Seen")),
                    env.flags.iter().any(|flag| flag.contains("Flagged")),
                    folder.id,
                    env.uid as i64,
                ],
            )?;
            continue;
        }
        let is_new_incoming = env.uid > folder.last_synced_uid;
        let email_id = Uuid::new_v4().to_string();
        let smart_category =
            crate::ffi::organize_api::heuristic_classify(&env.from_address, &env.subject);
        let to_addresses_json =
            serde_json::to_string(&env.to_addresses).unwrap_or_else(|_| "[]".to_string());
        let inserted_rows = conn.execute(
            "INSERT OR IGNORE INTO emails
             (id, account_id, folder_id, uid, message_id, in_reply_to, subject,
              from_address, from_name, to_addresses, cc_addresses, date, snippet,
              is_read, is_starred, is_draft, has_attachments, raw_size, created_at, smart_category,
              remote_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 0, ?16, ?17, ?18, ?19, ?20)",
            params![
                email_id,
                account_id,
                folder.id,
                env.uid as i64,
                if env.message_id.is_empty() {
                    Option::<String>::None
                } else {
                    Some(env.message_id.clone())
                },
                env.in_reply_to,
                env.subject,
                env.from_address,
                env.from_name,
                &to_addresses_json,
                serde_json::to_string(&env.cc_addresses).unwrap_or_else(|_| "[]".to_string()),
                normalize_envelope_date(&env.date),
                env.subject.chars().take(100).collect::<String>(),
                env.flags.iter().any(|f| f.contains("Seen")),
                env.flags.iter().any(|f| f.contains("Flagged")),
                env.has_attachments,
                env.size as i64,
                now,
                smart_category,
                env.remote_id,
            ],
        )?;
        if inserted_rows == 0 {
            continue;
        }
        inserted += inserted_rows;
        for att in &env.attachments {
            conn.execute(
                "INSERT OR IGNORE INTO attachments (id, email_id, part_id, filename, mime_type, size, content_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    Uuid::new_v4().to_string(),
                    email_id,
                    att.part_id,
                    att.filename,
                    att.mime_type,
                    att.size,
                    att.content_id.clone().or_else(|| Some(att.part_id.clone()))
                ],
            )?;
        }

        if is_sent_folder {
            let mut recipients = env.to_addresses.clone();
            recipients.extend(env.cc_addresses.iter().cloned());
            let _ = crate::ffi::gatekeeper_api::auto_approve_recipients(
                conn,
                account_id,
                &recipients,
                false,
            );
        }

        // During baseline bootstrap / UIDVALIDITY reset, auto-approve every historical Inbox
        // sender (even when uid <= last_synced_uid) so enabling Gatekeeper never false-positives.
        if is_inbox_folder && (rebuilding_baseline || reset_required) {
            let _ = crate::ffi::gatekeeper_api::screen_incoming_sender(
                conn,
                account_id,
                &env.from_address,
                env.from_name.as_deref(),
                env.in_reply_to.as_deref(),
                &email_id,
                true,
            );
        }

        if is_new_incoming {
            let is_history = baseline_end.is_some_and(|end_ms| received_before(env, end_ms));
            // Explicit user mail rules always evaluate before Gatekeeper screening.
            // They act on arriving mail, not on the history a first listing brings.
            let rule_trashed = !(is_history || reset_required)
                && !enabled_rules.is_empty()
                && crate::ffi::organize_api::evaluate_loaded_rules_for_email_in_tx(
                    conn,
                    account_id,
                    &email_id,
                    &enabled_rules,
                    Some(&crate::ffi::organize_api::EmailForRules {
                        from_address: env.from_address.clone(),
                        to_addresses: to_addresses_json,
                        subject: env.subject.clone(),
                        body_text: None,
                        has_attachments: env.has_attachments,
                    }),
                )?;
            // A delete rule's mail is never announced, including a copy that
            // another device already moved to Trash.
            if rule_trashed {
                continue;
            }
            let email_status: Option<(bool, String)> = conn
                .query_row(
                    "SELECT is_read, folder_id FROM emails WHERE id = ?1",
                    params![&email_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;

            if let Some((is_read, current_folder_id)) = email_status {
                if current_folder_id == folder.id {
                    let screening_outcome = if is_inbox_folder {
                        crate::ffi::gatekeeper_api::screen_incoming_sender(
                            conn,
                            account_id,
                            &env.from_address,
                            env.from_name.as_deref(),
                            env.in_reply_to.as_deref(),
                            &email_id,
                            rebuilding_baseline || reset_required,
                        )?
                    } else {
                        crate::ffi::gatekeeper_api::ScreeningOutcome::Approved
                    };

                    if screening_outcome == crate::ffi::gatekeeper_api::ScreeningOutcome::Pending {
                        gatekeeper_pending.push(GatekeeperPendingArrival {
                            sender_email: crate::ffi::gatekeeper_api::normalize_sender_email(
                                &env.from_address,
                            ),
                            sender_name: env.from_name.clone(),
                            email_id: email_id.clone(),
                            subject: env.subject.clone(),
                        });
                        continue;
                    }
                    if screening_outcome == crate::ffi::gatekeeper_api::ScreeningOutcome::Blocked {
                        continue;
                    }

                    if !is_read && !is_history {
                        arrivals.push(NewMailArrival {
                            email_id: email_id.clone(),
                            message_id: if env.message_id.is_empty() {
                                email_id.clone()
                            } else {
                                env.message_id.clone()
                            },
                            sender: env
                                .from_name
                                .clone()
                                .filter(|name| !name.is_empty())
                                .unwrap_or_else(|| env.from_address.clone()),
                            subject: env.subject.clone(),
                            category: smart_category.to_string(),
                            cursor: u64::from(env.uid),
                            epoch: u64::from(effective_uid_validity),
                            arrived_at_ms: arrived_at_ms(
                                env.internal_date,
                                chrono::Utc::now().timestamp_millis(),
                            ),
                        });
                    }
                }
            }
        }
    }
    if update_counts {
        conn.execute(
            "UPDATE folders SET total_count = (SELECT COUNT(*) FROM emails WHERE folder_id = ?1),
                 unread_count = (SELECT COUNT(*) FROM emails WHERE folder_id = ?1 AND is_read = 0),
                 last_synced_uid = ?2, uid_validity = ?3 WHERE id = ?1",
            params![folder.id, max_uid as i64, effective_uid_validity as i64],
        )?;
    } else {
        conn.execute(
            "UPDATE folders SET last_synced_uid = ?2, uid_validity = ?3 WHERE id = ?1",
            params![folder.id, max_uid as i64, effective_uid_validity as i64],
        )?;
    }
    Ok((inserted, arrivals, gatekeeper_pending))
}

fn normalize_envelope_date(date: &str) -> String {
    chrono::DateTime::parse_from_rfc2822(date)
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(date))
        .map(|date| {
            date.with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        })
        // Missing or malformed provider dates have no trustworthy instant.
        .unwrap_or_else(|_| date.to_string())
}

fn existing_uids(
    conn: &rusqlite::Connection,
    folder_id: &str,
    envelopes: &[ImapEnvelope],
) -> Result<std::collections::HashSet<u32>> {
    let uids: Vec<u32> = envelopes.iter().map(|env| env.uid).collect();
    if uids.is_empty() {
        return Ok(std::collections::HashSet::new());
    }
    let mut result = std::collections::HashSet::new();
    for chunk in uids.chunks(500) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let query = format!(
            "SELECT uid FROM emails
             WHERE folder_id = ? AND uid IN ({placeholders})"
        );
        let mut params_vec: Vec<Box<dyn rusqlite::types::ToSql>> =
            vec![Box::new(folder_id.to_string())];
        for uid in chunk {
            params_vec.push(Box::new(*uid as i64));
        }
        let refs: Vec<&dyn rusqlite::types::ToSql> =
            params_vec.iter().map(|p| p.as_ref()).collect();
        let mut stmt = conn.prepare(&query)?;
        let rows = stmt.query_map(refs.as_slice(), |row| row.get::<_, i64>(0))?;
        for row in rows.flatten() {
            if let Ok(uid) = u32::try_from(row) {
                result.insert(uid);
            }
        }
    }
    Ok(result)
}

/// Selects the single folder to pin IMAP IDLE on: always INBOX when present so
/// incoming mail is never starved behind 120s sequential IDLE holds on other folders.
fn select_idle_inbox_target(folders: &[FolderSyncTarget]) -> Option<FolderSyncTarget> {
    folders
        .iter()
        .find(|f| {
            f.folder_type.eq_ignore_ascii_case("inbox") || f.path.eq_ignore_ascii_case("INBOX")
        })
        .or_else(|| folders.first())
        .cloned()
}

async fn idle_wait_once_with_client(
    ctx: Arc<AppCtx>,
    account_id: &str,
    persistent_client: Arc<std::sync::Mutex<Option<Box<dyn MailboxBackend>>>>,
) -> Result<bool> {
    let account_id = account_id.to_string();
    tokio::task::spawn_blocking(move || {
        // The database is one connection behind a mutex, and an IDLE wait blocks
        // for minutes: read what is needed, then release it before waiting.
        let mut resolved =
            resolve_account_auth_pooled(&ctx.pool, &ctx.credential_key, &account_id)?;
        if !resolved.account.protocol.capabilities().watch {
            let held = persistent_client
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(client) = held {
                safe_logout(client);
            }
            return Ok(false);
        }
        let folders = ctx.with_db(|conn| sync_targets(conn, &account_id))?;
        let Some(inbox) = select_idle_inbox_target(&folders) else {
            return Ok(false);
        };
        let mut client = match persistent_client
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            Some(existing) => existing,
            None => {
                connect_mailbox_with_retry_pooled(&ctx.pool, &ctx.credential_key, &mut resolved)?
            }
        };
        match client.wait_for_changes(&inbox.path, IDLE_TIMEOUT) {
            Ok(changed) => {
                *persistent_client
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(client);
                Ok(changed)
            }
            Err(err) => {
                safe_logout(client);
                Err(err.into())
            }
        }
    })
    .await
    .map_err(|e| MailFfiError::Internal(format!("idle join error: {e}")))?
}

#[cfg(test)]
#[path = "sync_review_tests.rs"]
mod review_tests;

#[cfg(test)]
#[path = "sync_wire_review_tests.rs"]
mod wire_review_tests;

#[cfg(test)]
#[path = "sync_rule_tests.rs"]
mod rule_tests;

#[cfg(test)]
#[path = "sync_backfill_wake_tests.rs"]
mod backfill_wake_tests;

#[cfg(test)]
#[path = "sync_cursor_tests.rs"]
mod cursor_tests;

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    #[test]
    fn existing_uids_empty_input() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
        let ids = existing_uids(&conn, "inbox", &[]).unwrap();
        assert!(ids.is_empty());
    }

    #[test]
    fn existing_uids_handles_large_uid_sets_without_exceeding_variable_limit() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
        let envelopes: Vec<ImapEnvelope> = (1..=40_000)
            .map(|uid| ImapEnvelope {
                internal_date: None,
                uid,
                remote_id: None,
                message_id: format!("<{uid}@example.com>"),
                in_reply_to: None,
                subject: "test".to_string(),
                from_address: "a@example.com".to_string(),
                from_name: None,
                to_addresses: vec![],
                cc_addresses: vec![],
                date: "2026-08-01T00:00:00Z".to_string(),
                flags: vec![],
                size: 100,
                has_attachments: false,
                attachments: vec![],
            })
            .collect();
        let ids = existing_uids(&conn, "inbox", &envelopes).unwrap();
        assert!(ids.is_empty());
    }

    #[test]
    fn existing_uids_are_scoped_to_folder() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, display_name, auth_type, imap_host, smtp_host, username)
             VALUES ('acc1', 'a@example.com', 'A', 'password', 'imap.example.com', 'smtp.example.com', 'a@example.com')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type)
             VALUES ('all-mail', 'acc1', 'All Mail', '[Gmail]/All Mail', 'archive'),
                    ('inbox', 'acc1', 'Inbox', 'INBOX', 'inbox')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, date)
             VALUES ('email1', 'acc1', 'all-mail', 10, '<same@example.com>', 'Subject', '2026-07-31T00:00:00Z')",
            [],
        )
        .unwrap();
        let envelopes = vec![ImapEnvelope {
            internal_date: None,
            uid: 10,
            remote_id: None,
            message_id: "<same@example.com>".to_string(),
            in_reply_to: None,
            subject: "Subject".to_string(),
            from_address: "sender@example.com".to_string(),
            from_name: None,
            to_addresses: vec![],
            cc_addresses: vec![],
            date: "2026-07-31T00:00:00Z".to_string(),
            flags: vec![],
            size: 1,
            has_attachments: false,
            attachments: vec![],
        }];

        let ids = existing_uids(&conn, "inbox", &envelopes).unwrap();
        assert!(ids.is_empty());
    }

    #[test]
    fn zero_server_uid_validity_does_not_delete_cached_messages() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, display_name, auth_type, imap_host, smtp_host, username)
             VALUES ('acc1', 'a@example.com', 'A', 'password', 'imap.example.com', 'smtp.example.com', 'a@example.com')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type, last_synced_uid, uid_validity)
             VALUES ('inbox', 'acc1', 'Inbox', 'INBOX', 'inbox', 10, 1234)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, date)
             VALUES ('email1', 'acc1', 'inbox', 10, '<cached@example.com>', 'Cached', '2026-07-31T00:00:00Z')",
            [],
        )
        .unwrap();
        let folder = FolderSyncTarget {
            id: "inbox".to_string(),
            path: "INBOX".to_string(),
            folder_type: "inbox".to_string(),
            last_synced_uid: 10,
            uid_validity: 1234,
        };

        insert_envelopes(&conn, "acc1", &folder, &[], 0).unwrap();

        let email_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM emails WHERE folder_id = 'inbox'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let uid_validity: i64 = conn
            .query_row(
                "SELECT uid_validity FROM folders WHERE id = 'inbox'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(email_count, 1);
        assert_eq!(uid_validity, 1234);
    }

    #[test]
    fn uidvalidity_reset_replaces_messages_and_resets_cursor_atomically() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, display_name, auth_type, imap_host, smtp_host, username)
             VALUES ('acc1', 'a@example.com', 'A', 'password', 'imap.example.com', 'smtp.example.com', 'a@example.com')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type, last_synced_uid, uid_validity)
             VALUES ('inbox', 'acc1', 'Inbox', 'INBOX', 'inbox', 99, 1234)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, date)
             VALUES ('stale', 'acc1', 'inbox', 99, '<stale@example.com>', 'Stale', '2026-07-31T00:00:00Z')",
            [],
        )
        .unwrap();
        let folder = FolderSyncTarget {
            id: "inbox".to_string(),
            path: "INBOX".to_string(),
            folder_type: "inbox".to_string(),
            last_synced_uid: 99,
            uid_validity: 1234,
        };
        let envelopes = vec![ImapEnvelope {
            internal_date: None,
            uid: 1,
            remote_id: None,
            message_id: "".to_string(),
            in_reply_to: None,
            subject: "Fresh after reset".to_string(),
            from_address: "sender@example.com".to_string(),
            from_name: None,
            to_addresses: vec![],
            cc_addresses: vec![],
            date: "2026-08-01T00:00:00Z".to_string(),
            flags: vec![],
            size: 1,
            has_attachments: false,
            attachments: vec![],
        }];

        let inserted = insert_envelopes(&conn, "acc1", &folder, &envelopes, 5678).unwrap();
        assert_eq!(inserted, 1);

        let rows: Vec<(i64, Option<String>)> = conn
            .prepare("SELECT uid, message_id FROM emails WHERE folder_id = 'inbox' ORDER BY uid")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(rows, vec![(1, None)]);

        let (last_synced_uid, uid_validity): (i64, i64) = conn
            .query_row(
                "SELECT last_synced_uid, uid_validity FROM folders WHERE id = 'inbox'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(last_synced_uid, 1);
        assert_eq!(uid_validity, 5678);
    }

    #[test]
    fn duplicate_message_ids_and_empty_message_ids_are_preserved_when_uids_differ() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, display_name, auth_type, imap_host, smtp_host, username)
             VALUES ('acc1', 'a@example.com', 'A', 'password', 'imap.example.com', 'smtp.example.com', 'a@example.com')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type, last_synced_uid, uid_validity)
             VALUES ('inbox', 'acc1', 'Inbox', 'INBOX', 'inbox', 0, 1234)",
            [],
        )
        .unwrap();
        let folder = FolderSyncTarget {
            id: "inbox".to_string(),
            path: "INBOX".to_string(),
            folder_type: "inbox".to_string(),
            last_synced_uid: 0,
            uid_validity: 1234,
        };
        let envelopes = vec![
            ImapEnvelope {
                internal_date: None,
                uid: 10,
                remote_id: None,
                message_id: "<dup@example.com>".to_string(),
                in_reply_to: None,
                subject: "First dup".to_string(),
                from_address: "sender@example.com".to_string(),
                from_name: None,
                to_addresses: vec![],
                cc_addresses: vec![],
                date: "2026-08-01T00:00:00Z".to_string(),
                flags: vec![],
                size: 1,
                has_attachments: false,
                attachments: vec![],
            },
            ImapEnvelope {
                internal_date: None,
                uid: 11,
                remote_id: None,
                message_id: "<dup@example.com>".to_string(),
                in_reply_to: None,
                subject: "Second dup".to_string(),
                from_address: "sender@example.com".to_string(),
                from_name: None,
                to_addresses: vec![],
                cc_addresses: vec![],
                date: "2026-08-01T00:00:01Z".to_string(),
                flags: vec![],
                size: 1,
                has_attachments: false,
                attachments: vec![],
            },
            ImapEnvelope {
                internal_date: None,
                uid: 12,
                remote_id: None,
                message_id: "".to_string(),
                in_reply_to: None,
                subject: "Empty id".to_string(),
                from_address: "sender@example.com".to_string(),
                from_name: None,
                to_addresses: vec![],
                cc_addresses: vec![],
                date: "2026-08-01T00:00:02Z".to_string(),
                flags: vec![],
                size: 1,
                has_attachments: false,
                attachments: vec![],
            },
        ];

        let inserted = insert_envelopes(&conn, "acc1", &folder, &envelopes, 1234).unwrap();
        assert_eq!(inserted, 3);

        let rows: Vec<(i64, Option<String>)> = conn
            .prepare("SELECT uid, message_id FROM emails WHERE folder_id = 'inbox' ORDER BY uid")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                (10, Some("<dup@example.com>".to_string())),
                (11, Some("<dup@example.com>".to_string())),
                (12, None),
            ]
        );
    }

    #[test]
    fn attachments_store_global_id_and_part_id() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, display_name, auth_type, imap_host, smtp_host, username)
             VALUES ('acc1', 'a@example.com', 'A', 'password', 'imap.example.com', 'smtp.example.com', 'a@example.com')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type, last_synced_uid, uid_validity)
             VALUES ('inbox', 'acc1', 'Inbox', 'INBOX', 'inbox', 0, 1234)",
            [],
        )
        .unwrap();
        let folder = FolderSyncTarget {
            id: "inbox".to_string(),
            path: "INBOX".to_string(),
            folder_type: "inbox".to_string(),
            last_synced_uid: 0,
            uid_validity: 1234,
        };
        let envelopes = vec![ImapEnvelope {
            internal_date: None,
            uid: 10,
            remote_id: None,
            message_id: "<with-att@example.com>".to_string(),
            in_reply_to: None,
            subject: "Attachment".to_string(),
            from_address: "sender@example.com".to_string(),
            from_name: None,
            to_addresses: vec![],
            cc_addresses: vec![],
            date: "2026-08-01T00:00:00Z".to_string(),
            flags: vec![],
            size: 1,
            has_attachments: true,
            attachments: vec![ferryx_mail_core::imap_client::ImapAttachmentMeta {
                part_id: "2.1".to_string(),
                filename: Some("file.pdf".to_string()),
                mime_type: "application/pdf".to_string(),
                size: 123,
                content_id: None,
            }],
        }];

        insert_envelopes(&conn, "acc1", &folder, &envelopes, 1234).unwrap();

        let (id, part_id, content_id): (String, String, Option<String>) = conn
            .query_row(
                "SELECT id, part_id, content_id FROM attachments LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_ne!(id, "2.1");
        assert_eq!(part_id, "2.1");
        assert_eq!(content_id.as_deref(), Some("2.1"));
    }

    #[test]
    fn muted_threads_do_not_arrive() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO accounts (id, email, display_name, auth_type, imap_host, smtp_host, username)
             VALUES ('acc1', 'a@example.com', 'A', 'password', 'imap.example.com', 'smtp.example.com', 'a@example.com');
             INSERT INTO folders (id, account_id, name, path, folder_type)
             VALUES ('inbox', 'acc1', 'Inbox', 'INBOX', 'inbox');
             INSERT INTO emails (id, account_id, folder_id, uid, message_id, in_reply_to, subject, from_address, date)
             VALUES ('e1', 'acc1', 'inbox', 1, '<root@x>', NULL, 's', 'b@x', '2026-01-01 00:00:00'),
                    ('e2', 'acc1', 'inbox', 2, '<reply@x>', '<root@x>', 's', 'b@x', '2026-01-02 00:00:00'),
                    ('e3', 'acc1', 'inbox', 3, '<other@x>', NULL, 't', 'c@x', '2026-01-03 00:00:00');
             INSERT INTO muted_threads (id, account_id, thread_id) VALUES ('m', 'acc1', '<root@x>');",
        )
        .unwrap();
        let arrival = |id: &str, message_id: &str| NewMailArrival {
            email_id: id.to_string(),
            message_id: message_id.to_string(),
            sender: "b".to_string(),
            subject: "s".to_string(),
            category: "personal".to_string(),
            cursor: 1,
            epoch: 1,
            arrived_at_ms: 0,
        };

        let audible = without_muted(
            &conn,
            "acc1",
            vec![arrival("e2", "<reply@x>"), arrival("e3", "<other@x>")],
        );

        assert_eq!(audible, vec![arrival("e3", "<other@x>")]);
        assert_eq!(
            muted_message_ids(&conn, "acc1").unwrap(),
            vec!["<reply@x>".to_string(), "<root@x>".to_string()]
        );
    }

    #[test]
    fn without_muted_fast_paths_empty_muted_set_and_caches_sibling_thread_arrivals() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
        ferryx_mail_core::db::ensure_email_perf_indexes(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO accounts (id, email, display_name, auth_type, imap_host, smtp_host, username)
             VALUES ('acc1', 'a@example.com', 'A', 'password', 'imap.example.com', 'smtp.example.com', 'a@example.com'),
                    ('acc2', 'b@example.com', 'B', 'password', 'imap.example.com', 'smtp.example.com', 'b@example.com');
             INSERT INTO folders (id, account_id, name, path, folder_type)
             VALUES ('inbox1', 'acc1', 'Inbox', 'INBOX', 'inbox'),
                    ('inbox2', 'acc2', 'Inbox', 'INBOX', 'inbox');
             INSERT INTO emails (id, account_id, folder_id, uid, message_id, in_reply_to, subject, from_address, date)
             VALUES ('e1', 'acc1', 'inbox1', 1, '<root@x>', NULL, 's', 'b@x', '2026-01-01 00:00:00'),
                    ('e2', 'acc1', 'inbox1', 2, '<reply1@x>', '<root@x>', 's', 'b@x', '2026-01-02 00:00:00'),
                    ('e3', 'acc1', 'inbox1', 3, '<reply2@x>', '<reply1@x>', 's', 'b@x', '2026-01-03 00:00:00'),
                    ('e4', 'acc1', 'inbox1', 4, '<other@x>', NULL, 't', 'c@x', '2026-01-04 00:00:00');",
        )
        .unwrap();
        let arrival = |id: &str, message_id: &str| NewMailArrival {
            email_id: id.to_string(),
            message_id: message_id.to_string(),
            sender: "b".to_string(),
            subject: "s".to_string(),
            category: "personal".to_string(),
            cursor: 1,
            epoch: 1,
            arrived_at_ms: 0,
        };

        // Empty arrivals fast-path.
        assert!(without_muted(&conn, "acc1", Vec::new()).is_empty());

        // Zero muted threads fast-path keeps every arrival untouched.
        let batch = vec![
            arrival("e2", "<reply1@x>"),
            arrival("e3", "<reply2@x>"),
            arrival("e4", "<other@x>"),
        ];
        assert_eq!(without_muted(&conn, "acc1", batch.clone()), batch);

        // Muting the thread on acc2 must not suppress acc1.
        conn.execute(
            "INSERT INTO muted_threads (id, account_id, thread_id) VALUES ('m2', 'acc2', '<root@x>')",
            [],
        )
        .unwrap();
        assert_eq!(without_muted(&conn, "acc1", batch.clone()), batch);

        // Muting root on acc1 suppresses both sibling replies while keeping unrelated mail.
        conn.execute(
            "INSERT INTO muted_threads (id, account_id, thread_id) VALUES ('m1', 'acc1', '<root@x>')",
            [],
        )
        .unwrap();
        assert_eq!(
            without_muted(&conn, "acc1", batch),
            vec![arrival("e4", "<other@x>")]
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_without_muted() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
        ferryx_mail_core::db::ensure_email_perf_indexes(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO accounts (id, email, display_name, auth_type, imap_host, smtp_host, username)
             VALUES ('acc1', 'a@example.com', 'A', 'password', 'imap.example.com', 'smtp.example.com', 'a@example.com');
             INSERT INTO folders (id, account_id, name, path, folder_type)
             VALUES ('inbox1', 'acc1', 'Inbox', 'INBOX', 'inbox');",
        )
        .unwrap();
        {
            let tx = conn.transaction().unwrap();
            let mut stmt = tx
                .prepare(
                    "INSERT INTO emails (id, account_id, folder_id, uid, message_id, in_reply_to, subject, from_address, date)
                     VALUES (?1, 'acc1', 'inbox1', ?2, ?3, ?4, 's', 'b@x', '2026-01-01 00:00:00')",
                )
                .unwrap();
            for i in 1_i64..=200_i64 {
                let parent = if i == 1 {
                    None
                } else {
                    Some(format!("<t{}@x>", i - 1))
                };
                stmt.execute(params![format!("e{i}"), i, format!("<t{i}@x>"), parent])
                    .unwrap();
            }
            drop(stmt);
            tx.commit().unwrap();
        }
        let arrivals: Vec<NewMailArrival> = (151_i64..=200_i64)
            .map(|i| NewMailArrival {
                email_id: format!("e{i}"),
                message_id: format!("<t{i}@x>"),
                sender: "b".to_string(),
                subject: "s".to_string(),
                category: "personal".to_string(),
                cursor: i as u64,
                epoch: 1,
                arrived_at_ms: 0,
            })
            .collect();

        let t0 = std::time::Instant::now();
        for _ in 0..100 {
            let out = without_muted(&conn, "acc1", arrivals.clone());
            assert_eq!(out.len(), 50);
        }
        let zero_muted_avg_ms = t0.elapsed().as_secs_f64() * 1000.0 / 100.0;

        for i in 1..=20 {
            conn.execute(
                "INSERT INTO muted_threads (id, account_id, thread_id) VALUES (?1, 'acc1', ?2)",
                params![format!("m{i}"), format!("<other-muted-{i}@x>")],
            )
            .unwrap();
        }
        let t1 = std::time::Instant::now();
        for _ in 0..20 {
            let out = without_muted(&conn, "acc1", arrivals.clone());
            assert_eq!(out.len(), 50);
        }
        let twenty_muted_avg_ms = t1.elapsed().as_secs_f64() * 1000.0 / 20.0;
        println!(
            "10WH_BENCH without_muted_zero_avg_ms={zero_muted_avg_ms:.4} without_muted_20_cached_avg_ms={twenty_muted_avg_ms:.4}"
        );
    }

    #[test]
    fn an_arrival_carries_internaldate_or_else_the_first_seen_time() {
        assert_eq!(arrived_at_ms(Some(5_000), 9_000), 5_999);
        assert_eq!(arrived_at_ms(None, 9_000), 9_000);
    }

    #[test]
    fn new_inbox_insertions_emit_arrival_events() {
        assert!(should_emit_new_mail("inbox", 1));
        assert!(!should_emit_new_mail("inbox", 0));
        assert!(!should_emit_new_mail("sent", 1));
    }

    #[test]
    fn arrival_ordering_identity_includes_uid_validity_epoch() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, display_name, auth_type, imap_host, smtp_host, username)
             VALUES ('acc1', 'a@example.com', 'A', 'password', 'imap.example.com', 'smtp.example.com', 'a@example.com')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type, last_synced_uid, uid_validity)
             VALUES ('inbox', 'acc1', 'Inbox', 'INBOX', 'inbox', 0, 1234)",
            [],
        )
        .unwrap();
        let folder = FolderSyncTarget {
            id: "inbox".to_string(),
            path: "INBOX".to_string(),
            folder_type: "inbox".to_string(),
            last_synced_uid: 0,
            uid_validity: 1234,
        };
        let envelope = ImapEnvelope {
            internal_date: None,
            uid: 7,
            remote_id: None,
            message_id: "<epoch@example.com>".to_string(),
            in_reply_to: None,
            subject: "Epoch".to_string(),
            from_address: "sender@example.com".to_string(),
            from_name: None,
            to_addresses: vec![],
            cc_addresses: vec![],
            date: "2026-08-01T00:00:00Z".to_string(),
            flags: vec![],
            size: 1,
            has_attachments: false,
            attachments: vec![],
        };

        let (_, arrivals) =
            insert_envelopes_with_arrivals(&conn, "acc1", &folder, &[envelope], 5678).unwrap();
        assert_eq!(arrivals.len(), 1);
        assert_eq!(arrivals[0].cursor, 7);
        assert_eq!(arrivals[0].epoch, 5678);
    }

    #[test]
    fn uid_validity_rebuild_caches_history_then_publishes_next_arrival_once() {
        // Given a previously synchronized inbox from an older UIDVALIDITY epoch.
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, display_name, auth_type, imap_host, smtp_host, username)
             VALUES ('acc1', 'a@example.com', 'A', 'password', 'imap.example.com', 'smtp.example.com', 'a@example.com')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type, last_synced_uid, uid_validity)
             VALUES ('inbox', 'acc1', 'Inbox', 'INBOX', 'inbox', 99, 1234)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, date)
             VALUES ('stale', 'acc1', 'inbox', 99, '<stale@example.com>', 'Stale', '2026-07-31T00:00:00Z')",
            [],
        )
        .unwrap();
        let old_epoch = FolderSyncTarget {
            id: "inbox".to_string(),
            path: "INBOX".to_string(),
            folder_type: "inbox".to_string(),
            last_synced_uid: 99,
            uid_validity: 1234,
        };

        // When historical messages rebuild the cache under a new epoch.
        let historical = [
            test_envelope(1, "Historical one"),
            test_envelope(2, "Historical two"),
        ];
        let (baseline_inserted, baseline_arrivals) =
            sync_envelopes_into_cache(&mut conn, "acc1", &old_epoch, &historical, 5678).unwrap();

        // Then they are cached without producing arrival publications.
        assert_eq!(baseline_inserted, 2);
        assert!(baseline_arrivals.is_empty());
        let cached_uids: Vec<i64> = conn
            .prepare("SELECT uid FROM emails WHERE folder_id = 'inbox' ORDER BY uid")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(cached_uids, vec![1, 2]);

        // When the next genuine message arrives in that same new epoch.
        let new_epoch = sync_targets(&conn, "acc1").unwrap().remove(0);
        assert_eq!(new_epoch.last_synced_uid, 2);
        assert_eq!(new_epoch.uid_validity, 5678);
        let (arrival_inserted, arrivals) = sync_envelopes_into_cache(
            &mut conn,
            "acc1",
            &new_epoch,
            &[test_envelope(3, "Genuine arrival")],
            5678,
        )
        .unwrap();

        // Then exactly one publication carries the new epoch and cursor.
        assert_eq!(arrival_inserted, 1);
        assert_eq!(arrivals.len(), 1);
        assert_eq!(arrivals[0].subject, "Genuine arrival");
        assert_eq!(arrivals[0].cursor, 3);
        assert_eq!(arrivals[0].epoch, 5678);
        println!(
            "baseline_inserted={baseline_inserted} baseline_arrivals={} next_inserted={arrival_inserted} next_arrivals={} cursor={} epoch={}",
            baseline_arrivals.len(),
            arrivals.len(),
            arrivals[0].cursor,
            arrivals[0].epoch,
        );
    }

    #[test]
    fn initial_account_bootstrap_establishes_a_quiet_baseline_by_contract() {
        // Given a newly discovered inbox with no persisted UIDVALIDITY epoch.
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, display_name, auth_type, imap_host, smtp_host, username)
             VALUES ('acc1', 'a@example.com', 'A', 'password', 'imap.example.com', 'smtp.example.com', 'a@example.com')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type, last_synced_uid, uid_validity)
             VALUES ('inbox', 'acc1', 'Inbox', 'INBOX', 'inbox', 0, 0)",
            [],
        )
        .unwrap();
        let bootstrap = FolderSyncTarget {
            id: "inbox".to_string(),
            path: "INBOX".to_string(),
            folder_type: "inbox".to_string(),
            last_synced_uid: 0,
            uid_validity: 0,
        };

        // When existing mailbox history is cached for the first time.
        let (inserted, arrivals) = sync_envelopes_into_cache(
            &mut conn,
            "acc1",
            &bootstrap,
            &[test_envelope(10, "Existing mail")],
            2468,
        )
        .unwrap();

        // Then bootstrap is intentionally quiet while persisting its epoch and cursor.
        assert_eq!(inserted, 1);
        assert!(arrivals.is_empty());
        let state: (i64, i64) = conn
            .query_row(
                "SELECT last_synced_uid, uid_validity FROM folders WHERE id = 'inbox'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, (10, 2468));
    }

    fn test_envelope(uid: u32, subject: &str) -> ImapEnvelope {
        ImapEnvelope {
            internal_date: None,
            uid,
            remote_id: None,
            message_id: format!("<message-{uid}@example.com>"),
            in_reply_to: None,
            subject: subject.to_string(),
            from_address: "sender@example.com".to_string(),
            from_name: Some("Sender".to_string()),
            to_addresses: vec![],
            cc_addresses: vec![],
            date: "2026-08-01T00:00:00Z".to_string(),
            flags: vec![],
            size: 1,
            has_attachments: false,
            attachments: vec![],
        }
    }

    #[test]
    fn message_and_flag_batch_rolls_back_when_folder_cursor_update_fails() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, display_name, auth_type, imap_host, smtp_host, username)
             VALUES ('acc1', 'a@example.com', 'A', 'password', 'imap.example.com', 'smtp.example.com', 'a@example.com')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type, last_synced_uid, uid_validity)
             VALUES ('inbox', 'acc1', 'Inbox', 'INBOX', 'inbox', 10, 1234)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO emails (id, account_id, folder_id, uid, subject, date, is_read, is_starred)
             VALUES ('existing', 'acc1', 'inbox', 10, 'Existing', '2026-08-01T00:00:00Z', 0, 0)",
            [],
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_folder_cursor_update
             BEFORE UPDATE ON folders
             BEGIN
                 SELECT RAISE(ABORT, 'cursor rejected');
             END;",
        )
        .unwrap();
        let folder = FolderSyncTarget {
            id: "inbox".to_string(),
            path: "INBOX".to_string(),
            folder_type: "inbox".to_string(),
            last_synced_uid: 10,
            uid_validity: 1234,
        };
        let mut existing = test_envelope(10, "Existing");
        existing.flags = vec!["\\Seen".to_string(), "\\Flagged".to_string()];

        assert!(sync_envelopes_into_cache(
            &mut conn,
            "acc1",
            &folder,
            &[existing, test_envelope(11, "New")],
            1234,
        )
        .is_err());

        let rows: Vec<(i64, bool, bool)> = conn
            .prepare(
                "SELECT uid, is_read, is_starred FROM emails WHERE folder_id = 'inbox' ORDER BY uid",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(rows, vec![(10, false, false)]);
        let cursor: i64 = conn
            .query_row(
                "SELECT last_synced_uid FROM folders WHERE id = 'inbox'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cursor, 10);
    }

    #[test]
    fn duplicate_uids_in_one_sync_count_once() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, display_name, auth_type, imap_host, smtp_host, username)
             VALUES ('acc1', 'a@example.com', 'A', 'password', 'imap.example.com', 'smtp.example.com', 'a@example.com')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type, last_synced_uid, uid_validity)
             VALUES ('inbox', 'acc1', 'Inbox', 'INBOX', 'inbox', 0, 1234)",
            [],
        )
        .unwrap();
        let folder = FolderSyncTarget {
            id: "inbox".to_string(),
            path: "INBOX".to_string(),
            folder_type: "inbox".to_string(),
            last_synced_uid: 0,
            uid_validity: 1234,
        };
        let envelope = |subject: &str| ImapEnvelope {
            internal_date: None,
            uid: 10,
            remote_id: None,
            message_id: "<same@example.com>".to_string(),
            in_reply_to: None,
            subject: subject.to_string(),
            from_address: "sender@example.com".to_string(),
            from_name: None,
            to_addresses: vec![],
            cc_addresses: vec![],
            date: "2026-08-01T00:00:00Z".to_string(),
            flags: vec![],
            size: 1,
            has_attachments: false,
            attachments: vec![],
        };

        assert_eq!(
            insert_envelopes(
                &conn,
                "acc1",
                &folder,
                &[envelope("first"), envelope("second")],
                1234,
            )
            .unwrap(),
            1
        );
    }
}
