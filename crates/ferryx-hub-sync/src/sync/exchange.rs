//! Memory merge and the exchange round between two machines' memory stores.
//!
//! A requester (a standby's daemon) calls [`prepare_exchange`], sends the request over the paired
//! channel, and on an answer calls [`complete_exchange`] (on a failure [`record_exchange_failure`]).
//! The responder (the holder, or any role) answers with [`apply_exchange`]. Each side merges the
//! other's rows with the rule in the parent module's docs.
use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::{
    agent_memory, row_to_memory, sha256_hex, upsert_fts, MemoryExchangeRequest,
    MemoryExchangeResponse, MemoryMergeResult, MemoryRow, MemoryStore, SyncedMemory,
};
use crate::error::{HubError, Result};
use crate::storage::{now_rfc3339, WriteTx};
use crate::text_guard::looks_like_secret;

/// Most rows one page of an exchange carries in either direction.
pub const EXCHANGE_PAGE_ROWS: usize = 500;
/// Most serialized bytes one page carries. A row larger than this is never exchanged: pushes and
/// pulls pass over it (the cursor still moves), so it cannot hold the stream up.
/// [`super::put_memory`] refuses text that could produce such a row.
/// Body limit of the peer exchange route: one full page plus the envelope around it, well under
/// the relay's 8 MiB request cap even after end-to-end encoding.
pub use ferryx_hub_proto::sync::{EXCHANGE_BODY_MAX, EXCHANGE_PAGE_BYTES};

fn serialized_len(memory: &SyncedMemory) -> Result<usize> {
    serde_json::to_vec(memory)
        .map(|bytes| bytes.len())
        .map_err(|error| HubError::message(format!("serialize memory: {error}")))
}

pub(super) type Tx = sqlx::Transaction<'static, sqlx::Sqlite>;

/// The order versions of one memory are merged by: the greater version wins on every machine.
/// A user edit outranks every automated version, a tombstone ranks with the row it forgot (it
/// keeps that row's `edited_by_user`), and within a class the later `updated_at` wins, with
/// `origin_host_id`, the content hash and `deleted` breaking exact ties.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct VersionKey<'a> {
    edited_by_user: bool,
    instant: Option<chrono::DateTime<chrono::FixedOffset>>,
    updated_at: &'a str,
    origin_host_id: &'a str,
    content_sha256: &'a str,
    deleted: bool,
}

impl<'a> VersionKey<'a> {
    pub fn of(memory: &'a SyncedMemory) -> Self {
        Self {
            edited_by_user: memory.edited_by_user,
            instant: chrono::DateTime::parse_from_rfc3339(&memory.updated_at).ok(),
            updated_at: &memory.updated_at,
            origin_host_id: &memory.origin_host_id,
            content_sha256: &memory.content_sha256,
            deleted: memory.deleted,
        }
    }
}

/// The `updated_at` of a local write: now, or just after the version it replaces when that one
/// carries a later stamp (another machine's clock ahead of this one), so a local edit always
/// outranks the version it edits.
pub fn local_write_stamp(now: chrono::DateTime<chrono::Utc>, replaced: Option<&str>) -> String {
    let replaced = replaced
        .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
        .map(|stamp| stamp.with_timezone(&chrono::Utc));
    match replaced {
        Some(stamp) if stamp >= now => (stamp + chrono::Duration::microseconds(1)).to_rfc3339(),
        _ => now.to_rfc3339(),
    }
}

const SELECT_SYNC_ROW: &str = "SELECT memory_id, scope, project_binding, thread_id, content,
        origin_host_id, edited_by_user, deleted, revision, content_sha256, updated_at,
        received_from
   FROM synced_memories";

type SyncRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    i64,
    i64,
    i64,
    String,
    String,
    Option<String>,
);

fn split_sync_row(row: SyncRow) -> Result<(SyncedMemory, Option<String>)> {
    let received_from = row.11;
    let row: MemoryRow = (
        row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8, row.9, row.10,
    );
    Ok((row_to_memory(row)?, received_from))
}

/// What a merge did; `last_revision` is the highest local revision it assigned (0 for none).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MergeCounts {
    pub applied: usize,
    pub skipped: usize,
    pub rejected_secrets: usize,
    pub last_revision: i64,
}

impl From<MergeCounts> for MemoryMergeResult {
    fn from(counts: MergeCounts) -> Self {
        Self {
            applied: counts.applied,
            skipped: counts.skipped,
            rejected_secrets: counts.rejected_secrets,
            max_revision: counts.last_revision,
        }
    }
}

/// Merges `incoming` versions inside `tx`. A version is applied only when it outranks the stored
/// one ([`VersionKey`]); the same version again (an echo) is skipped without a revision bump.
/// Rows whose content looks like a secret are rejected, tombstones included, and a row larger
/// than a page is skipped. `received_from`
/// is recorded on every applied row so it is never sent back to that peer.
pub async fn merge_in(
    tx: &mut Tx,
    received_from: Option<&str>,
    incoming: &[SyncedMemory],
) -> Result<MergeCounts> {
    let mut counts = MergeCounts::default();
    let mut next_revision: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(revision), 0) FROM synced_memories")
            .fetch_one(&mut **tx)
            .await?;
    for item in incoming {
        if looks_like_secret(&item.content) {
            counts.rejected_secrets += 1;
            continue;
        }
        if serialized_len(item)? > EXCHANGE_PAGE_BYTES {
            counts.skipped += 1;
            continue;
        }
        let mut item = item.clone();
        item.content_sha256 = sha256_hex(&item.content);
        let stored: Option<MemoryRow> = sqlx::query_as(
            "SELECT memory_id, scope, project_binding, thread_id, content, origin_host_id,
                    edited_by_user, deleted, revision, content_sha256, updated_at
               FROM synced_memories
              WHERE memory_id = ?",
        )
        .bind(&item.memory_id)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some(stored) = stored {
            let stored = row_to_memory(stored)?;
            if VersionKey::of(&item) <= VersionKey::of(&stored) {
                counts.skipped += 1;
                continue;
            }
        }
        next_revision += 1;
        sqlx::query(
            "INSERT INTO synced_memories
                (memory_id, scope, project_binding, thread_id, content, origin_host_id,
                 edited_by_user, deleted, revision, content_sha256, updated_at, received_from)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(memory_id) DO UPDATE SET
                scope = excluded.scope,
                project_binding = excluded.project_binding,
                thread_id = excluded.thread_id,
                content = excluded.content,
                origin_host_id = excluded.origin_host_id,
                edited_by_user = excluded.edited_by_user,
                deleted = excluded.deleted,
                revision = excluded.revision,
                content_sha256 = excluded.content_sha256,
                updated_at = excluded.updated_at,
                received_from = excluded.received_from",
        )
        .bind(&item.memory_id)
        .bind(item.scope.as_str())
        .bind(&item.project_binding)
        .bind(&item.thread_id)
        .bind(&item.content)
        .bind(&item.origin_host_id)
        .bind(i64::from(item.edited_by_user))
        .bind(i64::from(item.deleted))
        .bind(next_revision)
        .bind(&item.content_sha256)
        .bind(&item.updated_at)
        .bind(received_from)
        .execute(&mut **tx)
        .await?;
        upsert_fts(tx, &item.memory_id, &item.content, item.deleted).await?;
        counts.applied += 1;
        counts.last_revision = next_revision;
    }
    Ok(counts)
}

/// One page of this store's rows after `since`, for `peer`: rows that came from `peer`, rows
/// that look like secrets and rows larger than a page are passed over (the cursor still moves
/// past them). Returns the rows,
/// the revision the page covers and whether more rows follow.
async fn page_for(
    tx: &mut Tx,
    peer: &str,
    since: i64,
    max_rows: usize,
) -> Result<(Vec<SyncedMemory>, i64, bool)> {
    let mut rows = Vec::new();
    let mut bytes = 0_usize;
    let mut through = since;
    loop {
        let batch: Vec<SyncRow> = sqlx::query_as(&format!(
            "{SELECT_SYNC_ROW} WHERE revision > ? ORDER BY revision ASC LIMIT ?"
        ))
        .bind(through)
        .bind(EXCHANGE_PAGE_ROWS as i64)
        .fetch_all(&mut **tx)
        .await?;
        let batch_len = batch.len();
        for row in batch {
            let (memory, received_from) = split_sync_row(row)?;
            if received_from.as_deref() == Some(peer) || looks_like_secret(&memory.content) {
                through = memory.revision;
                continue;
            }
            let size = serialized_len(&memory)?;
            if size > EXCHANGE_PAGE_BYTES {
                through = memory.revision;
                continue;
            }
            if rows.len() == max_rows || bytes + size > EXCHANGE_PAGE_BYTES {
                return Ok((rows, through, true));
            }
            bytes += size;
            through = memory.revision;
            rows.push(memory);
        }
        if batch_len < EXCHANGE_PAGE_ROWS {
            return Ok((rows, through, false));
        }
    }
}

#[derive(Debug, Default)]
struct PeerCursors {
    pulled_through: i64,
    pushed_through: i64,
}

async fn peer_cursors(tx: &mut Tx, peer: &str) -> Result<PeerCursors> {
    let row: Option<(i64, i64)> = sqlx::query_as(
        "SELECT pulled_through, pushed_through FROM memory_sync_peers WHERE peer_machine_id = ?",
    )
    .bind(peer)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row
        .map(|(pulled_through, pushed_through)| PeerCursors {
            pulled_through,
            pushed_through,
        })
        .unwrap_or_default())
}

async fn save_peer(tx: &mut Tx, peer: &str, cursors: &PeerCursors) -> Result<()> {
    sqlx::query(
        "INSERT INTO memory_sync_peers
            (peer_machine_id, pulled_through, pushed_through, last_synced_at, last_error)
         VALUES (?, ?, ?, ?, NULL)
         ON CONFLICT(peer_machine_id) DO UPDATE SET
            pulled_through = excluded.pulled_through,
            pushed_through = excluded.pushed_through,
            last_synced_at = excluded.last_synced_at,
            last_error = NULL",
    )
    .bind(peer)
    .bind(cursors.pulled_through)
    .bind(cursors.pushed_through)
    .bind(now_rfc3339())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

fn require_machine_id(raw: &str, field: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(HubError::message(format!("{field} must not be empty")));
    }
    Ok(trimmed.to_owned())
}

/// Idempotently merges a peer's memory versions (the hub's loopback merge route), recording the
/// peer as their source.
pub async fn merge_from_peer(
    store: &MemoryStore,
    peer_host_id: &str,
    incoming: &[SyncedMemory],
) -> Result<MemoryMergeResult> {
    let peer = require_machine_id(peer_host_id, "peerHostId")?;
    let mut tx = store.pool().begin_write().await?;
    let counts = merge_in(&mut tx, Some(&peer), incoming).await?;
    let mut cursors = peer_cursors(&mut tx, &peer).await?;
    if let Some(sent) = incoming.iter().map(|m| m.revision).max() {
        cursors.pulled_through = cursors.pulled_through.max(sent);
    }
    save_peer(&mut tx, &peer, &cursors).await?;
    tx.commit().await?;
    Ok(counts.into())
}

/// Serves one exchange round: merges the requester's rows, then answers one page of this store's
/// rows after `pullSince` (never the requester's own rows back), all in one transaction. A
/// `pullSince` beyond this store's newest revision (read before anything is merged) means the
/// requester knew a store that no longer exists here: its rows are not merged this round, and the
/// page starts from the beginning, so its `rowsThrough` stays below `pullSince` and tells the
/// requester to push everything again.
///
/// The responder records only what the requester has acknowledged: its push cursor for the peer
/// becomes `pullSince`, never the page it is about to answer, because that answer may be lost and
/// the cursor is the one this store pushes from when it becomes the requester.
pub async fn apply_exchange(
    store: &MemoryStore,
    request: MemoryExchangeRequest,
) -> Result<MemoryExchangeResponse> {
    apply_exchange_with(store, request, &[]).await
}

/// [`apply_exchange`] on a machine that supports the agent memory of `harnesses`: the round also
/// serves each of them the request offers, in the same transaction and out of the same page.
pub async fn apply_exchange_with(
    store: &MemoryStore,
    request: MemoryExchangeRequest,
    harnesses: &[String],
) -> Result<MemoryExchangeResponse> {
    let bot = request
        .parse_supervisor_id()
        .map_err(|error| HubError::message(error.to_string()))?;
    let peer = require_machine_id(&request.from_machine_id, "fromMachineId")?;
    let limit = request
        .limit
        .unwrap_or(EXCHANGE_PAGE_ROWS)
        .clamp(1, EXCHANGE_PAGE_ROWS);
    let mut tx = store.pool().begin_write().await?;
    let newest: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(revision), 0) FROM synced_memories")
        .fetch_one(&mut *tx)
        .await?;
    let store_replaced = request.pull_since > newest;
    let mut cursors = peer_cursors(&mut tx, &peer).await?;
    let counts = if store_replaced {
        MergeCounts::default()
    } else {
        if let Some(sent) = request.pushed.iter().map(|m| m.revision).max() {
            cursors.pulled_through = cursors.pulled_through.max(sent);
        }
        merge_in(&mut tx, Some(&peer), &request.pushed).await?
    };
    let since = if store_replaced {
        0
    } else {
        request.pull_since.max(0)
    };
    let (rows, rows_through, more) = page_for(&mut tx, &peer, since, limit).await?;
    cursors.pushed_through = since;
    save_peer(&mut tx, &peer, &cursors).await?;
    let agent_memory = match &request.agent_memory {
        Some(offer) if !harnesses.is_empty() => {
            let mut room = room_beside(&rows, limit)?;
            Some(agent_memory::serve(&mut tx, &bot, &peer, harnesses, offer, &mut room).await?)
        }
        _ => None,
    };
    tx.commit().await?;
    Ok(MemoryExchangeResponse {
        applied: counts.applied,
        skipped: counts.skipped,
        rejected_secrets: counts.rejected_secrets,
        rows,
        rows_through,
        more,
        supervisor_id: request.supervisor_id,
        agent_memory,
    })
}

/// What a page that already carries `rows` leaves for agent memory.
fn room_beside(rows: &[SyncedMemory], limit: usize) -> Result<agent_memory::Room> {
    let mut bytes = EXCHANGE_PAGE_BYTES;
    for row in rows {
        bytes = bytes.saturating_sub(serialized_len(row)?);
    }
    Ok(agent_memory::Room {
        rows: limit.saturating_sub(rows.len()),
        bytes,
    })
}

/// An exchange request ready to send, with what to record once it is answered.
#[derive(Debug, Clone)]
pub struct PreparedExchange {
    pub request: MemoryExchangeRequest,
    peer_machine_id: String,
    push_through: i64,
    push_more: bool,
    offered: agent_memory::Offered,
}

impl PreparedExchange {
    pub fn peer_machine_id(&self) -> &str {
        &self.peer_machine_id
    }
}

/// What one completed exchange round moved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExchangeOutcome {
    /// Rows this store sent.
    pub pushed: usize,
    /// Rows the peer sent back.
    pub pulled: usize,
    /// Pushed rows the peer applied.
    pub peer_applied: usize,
    /// Pulled rows this store applied.
    pub applied: usize,
    pub skipped: usize,
    pub rejected_secrets: usize,
    /// Pulled agent memory rows this store applied.
    pub agent_applied: usize,
    /// Another round has rows to move in either direction.
    pub more: bool,
}

impl ExchangeOutcome {
    pub fn changed(&self) -> bool {
        self.applied > 0 || self.peer_applied > 0
    }

    pub fn transferred(&self) -> usize {
        self.pushed + self.pulled
    }
}

/// Builds the next exchange request this store sends to `peer_machine_id`: one page of local rows
/// after the push cursor (never rows that came from that peer, never secrets) and the pull cursor.
/// Nothing is recorded until [`complete_exchange`].
pub async fn prepare_exchange(
    store: &MemoryStore,
    self_machine_id: &str,
    peer_machine_id: &str,
    limit: Option<usize>,
) -> Result<PreparedExchange> {
    prepare_exchange_for(
        store,
        &crate::supervisor_home::SupervisorId::default(),
        self_machine_id,
        peer_machine_id,
        limit,
        &[],
    )
    .await
}

/// [`prepare_exchange`] scoped to supervisor bot `bot`. `default` omits `supervisorId` on the
/// wire so older peers stay compatible; every other bot sends its id so responders isolate it.
/// Rows of `harnesses` travel in the bot's group once the peer has listed the harness.
pub async fn prepare_exchange_for(
    store: &MemoryStore,
    bot: &crate::supervisor_home::SupervisorId,
    self_machine_id: &str,
    peer_machine_id: &str,
    limit: Option<usize>,
    harnesses: &[String],
) -> Result<PreparedExchange> {
    let from = require_machine_id(self_machine_id, "fromMachineId")?;
    let peer = require_machine_id(peer_machine_id, "peerMachineId")?;
    let limit = limit
        .unwrap_or(EXCHANGE_PAGE_ROWS)
        .clamp(1, EXCHANGE_PAGE_ROWS);
    let mut tx = store.pool().begin().await?;
    let cursors = peer_cursors(&mut tx, &peer).await?;
    let (pushed, push_through, push_more) =
        page_for(&mut tx, &peer, cursors.pushed_through, limit).await?;
    let (agent_memory, offered) = if harnesses.is_empty() {
        (None, agent_memory::Offered::new())
    } else {
        let mut room = room_beside(&pushed, limit)?;
        let (offer, offered) =
            agent_memory::offer(&mut tx, bot, &peer, harnesses, &mut room).await?;
        (Some(offer), offered)
    };
    tx.rollback().await?;
    Ok(PreparedExchange {
        request: MemoryExchangeRequest {
            from_machine_id: from,
            pushed,
            pull_since: cursors.pulled_through,
            limit: Some(limit),
            supervisor_id: (!bot.is_default()).then(|| bot.as_str().to_owned()),
            agent_memory,
        },
        peer_machine_id: peer,
        push_through,
        push_more,
        offered,
    })
}

/// Records an answered round: merges the pulled rows and advances both cursors in one
/// transaction, so the push cursor moves only after an answer and the pull cursor only with the
/// merge that consumed the page. A `rowsThrough` below the request's `pullSince` means the peer's
/// store was replaced: everything is pushed again, rows that came from it included.
pub async fn complete_exchange(
    store: &MemoryStore,
    prepared: PreparedExchange,
    response: MemoryExchangeResponse,
) -> Result<ExchangeOutcome> {
    let bot = prepared
        .request
        .parse_supervisor_id()
        .map_err(|error| HubError::message(error.to_string()))?;
    let peer = prepared.peer_machine_id;
    let mut tx = store.pool().begin_write().await?;
    let peer_store_replaced = response.rows_through < prepared.request.pull_since;
    if peer_store_replaced {
        sqlx::query("UPDATE synced_memories SET received_from = NULL WHERE received_from = ?")
            .bind(&peer)
            .execute(&mut *tx)
            .await?;
    }
    let counts = merge_in(&mut tx, Some(&peer), &response.rows).await?;
    let mut cursors = peer_cursors(&mut tx, &peer).await?;
    if peer_store_replaced {
        cursors.pushed_through = 0;
    } else {
        cursors.pushed_through = cursors.pushed_through.max(prepared.push_through);
    }
    cursors.pulled_through = response.rows_through;
    save_peer(&mut tx, &peer, &cursors).await?;
    let agent = match &prepared.request.agent_memory {
        Some(offer) => {
            agent_memory::settle(
                &mut tx,
                &bot,
                &peer,
                offer,
                &prepared.offered,
                response.agent_memory.as_ref(),
            )
            .await?
        }
        None => agent_memory::Settled::default(),
    };
    tx.commit().await?;
    Ok(ExchangeOutcome {
        pushed: prepared.request.pushed.len(),
        pulled: response.rows.len(),
        peer_applied: response.applied,
        applied: counts.applied,
        skipped: counts.skipped + response.skipped,
        rejected_secrets: counts.rejected_secrets + response.rejected_secrets,
        agent_applied: agent.applied,
        more: prepared.push_more || response.more || peer_store_replaced || agent.more,
    })
}

/// Records a round that got no answer; both cursors stay where they were.
pub async fn record_exchange_failure(
    store: &MemoryStore,
    peer_machine_id: &str,
    error: &str,
) -> Result<()> {
    let peer = require_machine_id(peer_machine_id, "peerMachineId")?;
    sqlx::query(
        "INSERT INTO memory_sync_peers (peer_machine_id, last_error) VALUES (?, ?)
         ON CONFLICT(peer_machine_id) DO UPDATE SET last_error = excluded.last_error",
    )
    .bind(&peer)
    .bind(error)
    .execute(store.pool())
    .await?;
    Ok(())
}

/// One machine this store exchanges with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemorySyncPeer {
    pub peer_machine_id: String,
    pub pulled_through: i64,
    pub pushed_through: i64,
    pub last_synced_at: Option<String>,
    pub last_error: Option<String>,
}

type PeerRow = (String, i64, i64, Option<String>, Option<String>);

pub async fn list_sync_peers(store: &MemoryStore) -> Result<Vec<MemorySyncPeer>> {
    let rows: Vec<PeerRow> = sqlx::query_as(
        "SELECT peer_machine_id, pulled_through, pushed_through, last_synced_at, last_error
           FROM memory_sync_peers
          ORDER BY peer_machine_id ASC",
    )
    .fetch_all(store.pool())
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| MemorySyncPeer {
            peer_machine_id: r.0,
            pulled_through: r.1,
            pushed_through: r.2,
            last_synced_at: r.3,
            last_error: r.4,
        })
        .collect())
}

/// `hub_meta` completion marker written once legacy `hub.sqlite` `synced_memories` rows have been
/// drained into the standalone [`MemoryStore`].
pub const HUB_SYNCED_MEMORIES_MIGRATED_KEY: &str = "hub_synced_memories_migrated_v1";

async fn mark_hub_memories_migrated(tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>) -> Result<()> {
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, '1')
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(HUB_SYNCED_MEMORIES_MIGRATED_KEY)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Moves any rows left in `hub.sqlite`'s `synced_memories` into `store`: merged first (as this
/// machine's own rows, so they are pushed to the holder), then deleted from the hub database, so
/// a crash between the two steps only repeats an idempotent merge.
///
/// Guarded with an idempotent `hub_meta` completion marker (`hub_synced_memories_migrated_v1`)
/// and a `sqlite_master` table-existence check so a future release that drops `synced_memories`
/// returns cleanly with an empty [`MemoryMergeResult`].
pub async fn import_from_hub(
    hub_pool: &SqlitePool,
    store: &MemoryStore,
) -> Result<MemoryMergeResult> {
    let migrated: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(HUB_SYNCED_MEMORIES_MIGRATED_KEY)
        .fetch_optional(hub_pool)
        .await?;
    if migrated.as_deref() == Some("1") {
        return Ok(MemoryMergeResult::default());
    }

    let has_table: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'synced_memories'",
    )
    .fetch_optional(hub_pool)
    .await?;
    if has_table.is_none() {
        let mut hub_tx = hub_pool.begin_write().await?;
        mark_hub_memories_migrated(&mut hub_tx).await?;
        hub_tx.commit().await?;
        return Ok(MemoryMergeResult::default());
    }

    let rows: Vec<MemoryRow> = sqlx::query_as(
        "SELECT memory_id, scope, project_binding, thread_id, content, origin_host_id,
                edited_by_user, deleted, revision, content_sha256, updated_at
           FROM synced_memories
          ORDER BY revision ASC",
    )
    .fetch_all(hub_pool)
    .await?;
    if rows.is_empty() {
        let mut hub_tx = hub_pool.begin_write().await?;
        mark_hub_memories_migrated(&mut hub_tx).await?;
        hub_tx.commit().await?;
        return Ok(MemoryMergeResult::default());
    }
    let memories = rows
        .into_iter()
        .map(row_to_memory)
        .collect::<Result<Vec<_>>>()?;
    let mut tx = store.pool().begin_write().await?;
    let counts = merge_in(&mut tx, None, &memories).await?;
    tx.commit().await?;

    let has_fts: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'synced_memories_fts'",
    )
    .fetch_optional(hub_pool)
    .await?;
    let ids: HashSet<&str> = memories.iter().map(|m| m.memory_id.as_str()).collect();
    let mut hub_tx = hub_pool.begin_write().await?;
    for id in &ids {
        sqlx::query("DELETE FROM synced_memories WHERE memory_id = ?")
            .bind(id)
            .execute(&mut *hub_tx)
            .await?;
    }
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM synced_memories")
        .fetch_one(&mut *hub_tx)
        .await?;
    if has_fts.is_some() {
        if remaining == 0 {
            sqlx::query("DELETE FROM synced_memories_fts")
                .execute(&mut *hub_tx)
                .await?;
        } else {
            sqlx::query(
                "DELETE FROM synced_memories_fts
                  WHERE memory_id NOT IN (SELECT memory_id FROM synced_memories)",
            )
            .execute(&mut *hub_tx)
            .await?;
        }
    }
    if remaining == 0 {
        mark_hub_memories_migrated(&mut hub_tx).await?;
    }
    hub_tx.commit().await?;
    Ok(counts.into())
}

#[cfg(test)]
mod import_guard_tests {
    use super::*;

    #[tokio::test]
    async fn import_from_hub_handles_dropped_table_and_sets_completion_marker() {
        let hub = crate::storage::memory().await.unwrap();
        let store = MemoryStore::in_memory().await.unwrap();

        sqlx::query("DROP TABLE synced_memories_fts")
            .execute(&hub)
            .await
            .unwrap();
        sqlx::query("DROP TABLE synced_memories")
            .execute(&hub)
            .await
            .unwrap();

        let res = import_from_hub(&hub, &store).await.unwrap();
        assert_eq!(res, MemoryMergeResult::default());

        let marker: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
            .bind(HUB_SYNCED_MEMORIES_MIGRATED_KEY)
            .fetch_optional(&hub)
            .await
            .unwrap();
        assert_eq!(marker.as_deref(), Some("1"));

        // Second call short-circuits cleanly on the completion marker.
        assert_eq!(
            import_from_hub(&hub, &store).await.unwrap(),
            MemoryMergeResult::default()
        );
    }
}
