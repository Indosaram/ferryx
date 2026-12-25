//! Outbound chat replies. The text is what the caller supplies. Nothing here reads a pane.
use std::sync::Arc;

use sqlx::SqlitePool;

use super::router::{Outbound, PlatformRouter};
use super::session::SessionKey;
use crate::error::{PermanentRefusal, Result};
use crate::storage::now_rfc3339;

tokio::task_local! {
    static TRANSPORT: Arc<dyn Outbound>;
}

/// Runs `future` with `transport` taking every reply this task publishes, in place of the
/// Slack and Discord clients. The holder check still runs first, so a fake transport shows
/// exactly what a standby would have posted (tests outside this crate).
pub async fn with_transport<F: std::future::Future>(
    transport: Arc<dyn Outbound>,
    future: F,
) -> F::Output {
    TRANSPORT.scope(transport, future).await
}

pub async fn chat_reply(
    pool: &SqlitePool,
    session: &SessionKey,
    text: &str,
    platforms: Option<&PlatformRouter>,
) -> Result<i64> {
    // Only the lease holder sends; on a standby the stored row waits for the holder.
    if let Some(platforms) = platforms.filter(|_| crate::holder::is_holder_now()) {
        platforms.send(session, text).await?;
    }
    let id = enqueue(&mut *pool.acquire().await?, session, text, false).await?;
    if session
        .platform
        .eq_ignore_ascii_case(super::telegram::PLATFORM)
        && !has_test_transport()
    {
        deliver_telegram(pool, id, session, text).await;
        return Ok(id);
    }
    if publish(session, text).await? {
        mark_delivered(pool, id).await?;
    }
    Ok(id)
}

/// Queues `text` for `session` and posts it now through the claimed path, so a post that fails
/// stays queued for the outbox retry and is never sent twice. Returns where it landed when it
/// was posted now; `None` when it waits for the retry (no transport, a standby, a refusal).
pub async fn queue_and_post(
    pool: &SqlitePool,
    session: &SessionKey,
    text: &str,
) -> Result<Option<PostedMessage>> {
    let id = enqueue(&mut *pool.acquire().await?, session, text, true).await?;
    Ok(post_queued(pool, id, session).await)
}

/// Adds one row to the ledger. `direct` marks a line of a conversation with the owner: the
/// outbound rate cap never holds it and it is not mirrored back as the hub's own notice.
pub(crate) async fn enqueue(
    conn: &mut sqlx::SqliteConnection,
    session: &SessionKey,
    text: &str,
    direct: bool,
) -> Result<i64> {
    Ok(sqlx::query(
        "INSERT INTO chat_outbox(session_key, platform, text, created_at, direct)
         VALUES(?, ?, ?, ?, ?)",
    )
    .bind(session.storage_key())
    .bind(&session.platform)
    .bind(crate::outbound_redact::redact(text))
    .bind(now_rfc3339())
    .bind(direct)
    .execute(conn)
    .await?
    .last_insert_rowid())
}

/// Posts a row just queued for `session`. `None` when it waits for the outbox retry.
pub(crate) async fn post_queued(
    pool: &SqlitePool,
    id: i64,
    session: &SessionKey,
) -> Option<PostedMessage> {
    match deliver_stored_posted(pool, id, &session.storage_key(), "").await {
        Ok(Some(posted)) => {
            if let Err(error) = crate::report_feedback::posted_from_outbox(pool, id, &posted).await
            {
                tracing::warn!(%error, outbox_id = id, "posted chat reply was not remembered");
            }
            Some(posted)
        }
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(%error, outbox_id = id, platform = %session.platform, "chat reply was not posted; the outbox retry sends it");
            None
        }
    }
}

/// `hub_meta` key of the owner's own chat (a session storage key), written by the owner alert
/// loop at every start.
const OWNER_ADDRESS_KEY: &str = "owner_session";
/// The channel an owner session carries while no owner id is configured.
const UNADDRESSED: &str = "owner";

/// Records the owner's own chat, where a row with no usable address of its own goes.
pub async fn note_owner_address(pool: &SqlitePool, key: &str) -> Result<()> {
    if chat_address(key).is_none() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(OWNER_ADDRESS_KEY)
    .bind(key)
    .execute(pool)
    .await?;
    Ok(())
}

/// The session `key` names, when it is a chat a message can be posted to.
fn chat_address(key: &str) -> Option<SessionKey> {
    SessionKey::from_storage_key(key)
        .ok()
        .filter(|session| session.channel_id != UNADDRESSED && !session.channel_id.is_empty())
}

/// Where the owner can be reached now, other than `except`: his own chat, else the Slack home
/// channel.
async fn owner_address(
    pool: &SqlitePool,
    except: Option<&SessionKey>,
) -> Result<Option<SessionKey>> {
    let stored: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(OWNER_ADDRESS_KEY)
        .fetch_optional(pool)
        .await?;
    let home = crate::import::imported_slack_home(pool).await?;
    let same = |session: &SessionKey| {
        except.is_some_and(|except| {
            except.platform == session.platform && except.channel_id == session.channel_id
        })
    };
    Ok(stored
        .as_deref()
        .and_then(chat_address)
        .into_iter()
        .chain(home.map(|channel| {
            SessionKey::new("slack", None::<String>, channel, None::<String>, "owner")
        }))
        .find(|session| !same(session)))
}

/// Sends row `id` to `session` from now on. Nothing of it was posted yet, so it is cut into
/// messages again. Buttons are written in one platform's own format, so a row that moves to
/// another platform goes as its text alone.
async fn readdress(pool: &SqlitePool, id: i64, session: &SessionKey) -> Result<()> {
    sqlx::query(
        "UPDATE chat_outbox SET rerouted_from = COALESCE(rerouted_from, session_key),
            session_key = ?, platform = ?, send_chunks_json = NULL, send_next_at = NULL,
            blocks_json = CASE WHEN platform = ? COLLATE NOCASE THEN blocks_json END
          WHERE id = ? AND delivered_at IS NULL AND send_chunks_done = 0",
    )
    .bind(session.storage_key())
    .bind(&session.platform)
    .bind(&session.platform)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Records what a failed post means for its row. A platform that will never take it as
/// addressed sends it to the owner's own chat, once; one that will never take it at all ends
/// it as failed; anything else waits longer before each further try.
async fn note_failed_post(
    pool: &SqlitePool,
    id: i64,
    session: &SessionKey,
    error: &crate::HubError,
) -> Result<()> {
    let (attempts, posted, rerouted, uncertain): (i64, i64, Option<String>, Option<String>) =
        sqlx::query_as(
            "SELECT send_attempts + 1, send_chunks_done, rerouted_from, send_uncertain_at
               FROM chat_outbox WHERE id = ?",
        )
        .bind(id)
        .fetch_one(pool)
        .await?;
    if uncertain.is_some() {
        return Ok(());
    }
    let refusal = error.permanent_refusal();
    if refusal == Some(PermanentRefusal::Address) && posted == 0 && rerouted.is_none() {
        if let Some(owner) = owner_address(pool, Some(session)).await? {
            tracing::warn!(%error, outbox_id = id, channel = %session.channel_id, "an undeliverable message goes to the owner's own chat instead");
            return readdress(pool, id, &owner).await;
        }
    }
    let now = chrono::Utc::now();
    if refusal.is_some() {
        tracing::error!(%error, outbox_id = id, channel = %session.channel_id, "a message can never be delivered");
    }
    let wait = OUTBOX_SETTLE * (1 << (attempts - 1).clamp(0, 5));
    sqlx::query(
        "UPDATE chat_outbox SET send_attempts = ?, send_next_at = ?, failure = ?,
            failed_at = CASE WHEN ? THEN ? END
          WHERE id = ? AND delivered_at IS NULL",
    )
    .bind(attempts)
    .bind((now + wait).to_rfc3339())
    .bind(error.to_string())
    .bind(refusal.is_some())
    .bind(now.to_rfc3339())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Posts a stored Telegram row through the claimed, part-by-part path, so a part that fails
/// is resumed by the Telegram outbox drain instead of the whole text being sent again. A
/// failure leaves the row queued.
async fn deliver_telegram(pool: &SqlitePool, id: i64, session: &SessionKey, text: &str) {
    if let Err(error) = deliver_stored_posted(pool, id, &session.storage_key(), text).await {
        tracing::warn!(%error, outbox_id = id, "telegram message was not posted; the outbox drain retries it");
    }
}

/// An owner notice. On Slack a detected prompt is posted as answer buttons under the text;
/// the stored outbox row is the text alone, so a later flush never replays a stale card.
pub async fn chat_reply_card(
    pool: &SqlitePool,
    session: &SessionKey,
    text: &str,
    approval: Option<&crate::sessions::watch::ApprovalCard>,
) -> Result<i64> {
    let Some(card) = approval else {
        return chat_reply(pool, session, text, None).await;
    };
    let id = enqueue(&mut *pool.acquire().await?, session, text, false).await?;
    if session
        .platform
        .eq_ignore_ascii_case(super::telegram::PLATFORM)
        && !has_test_transport()
    {
        // The keyboard names only the prompt, the option and the screen revision; the click
        // finds the pane from what is remembered here. The rows stay with the outbox row, so
        // a retry (by part, see `post_slack_chunks`) still carries them.
        if let Some(keyboard) = super::telegram::approval_keyboard(card) {
            sqlx::query("UPDATE chat_outbox SET blocks_json = ? WHERE id = ?")
                .bind(serde_json::Value::Array(keyboard).to_string())
                .bind(id)
                .execute(pool)
                .await?;
            let mut conn = pool.acquire().await?;
            super::telegram::remember_card(&mut conn, card).await?;
        }
        deliver_telegram(pool, id, session, text).await;
        return Ok(id);
    }
    let posted = if !crate::holder::is_holder_now() {
        false
    } else if session.platform.eq_ignore_ascii_case("slack") {
        super::slack::publish_card(session, text, card).await?
    } else {
        publish(session, text).await?
    };
    if posted {
        mark_delivered(pool, id).await?;
    }
    Ok(id)
}

/// Where a posted message landed: the channel the platform reports and the message id
/// (Slack `ts`) when it returned one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostedMessage {
    pub channel: String,
    pub ts: Option<String>,
}

/// [`publish`] that returns where the message landed: the channel and message id the platform
/// reports, so an owner alert can remember which message carried it and a reply to that message
/// can be routed back to the pane.
async fn publish_posted(session: &SessionKey, text: &str) -> Result<Option<PostedMessage>> {
    if session.platform.eq_ignore_ascii_case("slack") && !has_test_transport() {
        return super::slack::publish_posted(session, text).await;
    }
    if session.platform.eq_ignore_ascii_case("discord") && !has_test_transport() {
        return super::discord::publish_posted(session, text).await;
    }
    if session
        .platform
        .eq_ignore_ascii_case(super::telegram::PLATFORM)
        && !has_test_transport()
    {
        return super::telegram::publish_posted(session, text).await;
    }
    Ok(publish(session, text).await?.then(|| PostedMessage {
        channel: session.channel_id.clone(),
        ts: None,
    }))
}

/// True when [`with_transport`] installed a transport for this task.
fn has_test_transport() -> bool {
    TRANSPORT.try_with(|_| ()).is_ok()
}

async fn publish(session: &SessionKey, text: &str) -> Result<bool> {
    // Only the lease holder posts; on a standby the row stays queued for the holder's flush.
    if !crate::holder::is_holder_now() {
        return Ok(false);
    }
    if let Ok(transport) = TRANSPORT.try_with(Arc::clone) {
        transport.send(session, text).await?;
        return Ok(true);
    }
    if session.platform.eq_ignore_ascii_case("slack") {
        return super::slack::publish(session, text).await;
    }
    if session.platform.eq_ignore_ascii_case("discord") {
        return super::discord::publish(session, text).await;
    }
    if session
        .platform
        .eq_ignore_ascii_case(super::telegram::PLATFORM)
    {
        return super::telegram::publish(session, text).await;
    }
    let _ = text;
    Ok(false)
}

/// Delivers replies that were stored before a token was available. One pass, not a poll.
pub async fn flush_pending(pool: &SqlitePool) -> Result<u64> {
    Ok(post_rows(pool, pending(pool).await?).await)
}

/// Posts `rows` one by one; a row that fails never holds back the ones after it.
async fn post_rows(pool: &SqlitePool, rows: Vec<(i64, String, String)>) -> u64 {
    let mut delivered = 0u64;
    for (id, key, text) in rows {
        match deliver_stored_posted(pool, id, &key, &text).await {
            Ok(Some(posted)) => {
                delivered += 1;
                // A retried owner alert is remembered by its posted message, as on first post.
                if let Err(error) =
                    crate::report_feedback::posted_from_outbox(pool, id, &posted).await
                {
                    tracing::warn!(id, %error, "retried owner alert was not remembered");
                }
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(id, %error, "stored chat reply was not delivered"),
        }
    }
    delivered
}

/// Publishes one stored outbox row now and marks it delivered when the transport took it.
/// A key that names no chat (a lane name, an owner not configured yet) goes to the owner's own
/// chat; false while that is unknown too.
pub async fn deliver_stored(pool: &SqlitePool, id: i64, key: &str, text: &str) -> Result<bool> {
    Ok(deliver_stored_posted(pool, id, key, text).await?.is_some())
}

/// [`deliver_stored`] that returns where the message landed, so the caller can remember the
/// posted message (an owner alert's Slack ts). `None` when no transport took it.
///
/// The row is claimed before the owner-rule recheck and the post, so overlapping senders (the
/// writer's own post, `flush_pending`, `flush_stale`, `drain_outbox`, another hub process on
/// the same database) post it at most once while a claim is live; a sender that finds the row
/// claimed reports `None` and leaves it to the claimant. An untaken post or one Slack
/// certainly did not take releases the claim so the row stays retryable.
///
/// On Slack the row posts as its rendered mrkdwn chunks ([`super::slack::outbox_chunks`]);
/// each confirmed chunk is recorded, so a retry resumes at the first unconfirmed chunk and
/// never reposts an earlier one. A chunk whose outcome is unknown (timeout, dropped
/// connection, unreadable answer), or one a crashed sender never recorded, makes the row
/// uncertain: it is never claimed again, and `report_status` reports it as `uncertain`.
pub async fn deliver_stored_posted(
    pool: &SqlitePool,
    id: i64,
    key: &str,
    _text: &str,
) -> Result<Option<PostedMessage>> {
    // Only the lease holder posts; a standby leaves the row unclaimed for the holder.
    if !crate::holder::is_holder_now() {
        return Ok(None);
    }
    let session = match chat_address(key) {
        Some(session) => session,
        None => {
            let Some(owner) = owner_address(pool, None).await? else {
                return Ok(None);
            };
            readdress(pool, id, &owner).await?;
            owner
        }
    };
    let Some(claim) = claim_send(pool, id).await? else {
        return Ok(None);
    };
    let direct: bool = sqlx::query_scalar("SELECT direct FROM chat_outbox WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await?;
    let posting = post_claimed(pool, id, &session, &claim);
    let posted = if direct {
        crate::outbound_rate::keep(posting).await
    } else {
        posting.await
    };
    match &posted {
        Ok(Some(receipt)) => {
            // Slack chunk delivery already finalized its fenced receipt.
            sqlx::query(
                "UPDATE chat_outbox SET delivered_at = ?, posted_channel = ?, posted_ts = ?,
                    send_claim = NULL, send_claim_until = NULL
                  WHERE id = ? AND delivered_at IS NULL AND send_claim = ?
                    AND send_uncertain_at IS NULL AND send_inflight IS NULL",
            )
            .bind(now_rfc3339())
            .bind(&receipt.channel)
            .bind(&receipt.ts)
            .bind(id)
            .bind(&claim)
            .execute(pool)
            .await?;
        }
        // Nothing (more) was posted, or Slack refused it: the row goes back to the retry. An
        // uncertain post stays excluded by `send_uncertain_at`, not by this claim.
        Ok(None) => release_send(pool, id, &claim).await?,
        Err(error) => {
            release_send(pool, id, &claim).await?;
            note_failed_post(pool, id, &session, error).await?;
        }
    }
    posted
}

/// How long a send claim on an outbox row holds. It must outlast one post including its
/// Slack table uploads (each call times out after 15 seconds); it only matters when the
/// claimant was cancelled or crashed before recording the outcome.
pub const OUTBOX_SEND_LEASE: chrono::Duration = chrono::Duration::minutes(5);

/// Atomically claims an undelivered, uncancelled row that has not failed for good and whose previous claim is absent or
/// expired. `None` when another sender holds it or it is finished.
async fn claim_send(pool: &SqlitePool, id: i64) -> Result<Option<String>> {
    let now = chrono::Utc::now();
    // The durable (claim UUID, inflight chunk index) identifies an unresolved attempt.
    // An expired lease is not proof that the previous sender failed to post.
    sqlx::query("UPDATE chat_outbox SET send_uncertain_at = COALESCE(send_uncertain_at, ?),
        send_uncertain_error = COALESCE(send_uncertain_error, 'chunk attempt has no durable outcome')
        WHERE id = ? AND delivered_at IS NULL AND send_inflight IS NOT NULL
          AND (send_claim IS NULL OR julianday(send_claim_until) <= julianday(?))")
        .bind(now.to_rfc3339()).bind(id).bind(now.to_rfc3339()).execute(pool).await?;
    let claim = uuid::Uuid::new_v4().to_string();
    let claimed = sqlx::query(
        "UPDATE chat_outbox SET send_claim = ?, send_claim_until = ?
          WHERE id = ? AND delivered_at IS NULL AND cancelled_at IS NULL AND failed_at IS NULL
            AND send_inflight IS NULL AND send_uncertain_at IS NULL
            AND (send_claim IS NULL OR julianday(send_claim_until) <= julianday(?))",
    )
    .bind(&claim)
    .bind((now + OUTBOX_SEND_LEASE).to_rfc3339())
    .bind(id)
    .bind(now.to_rfc3339())
    .execute(pool)
    .await?
    .rows_affected();
    Ok((claimed == 1).then_some(claim))
}

/// Drops this sender's claim; a claim another sender took over after expiry is left alone.
async fn release_send(pool: &SqlitePool, id: i64, claim: &str) -> Result<()> {
    sqlx::query(
        "UPDATE chat_outbox SET send_claim = NULL, send_claim_until = NULL
          WHERE id = ? AND send_claim = ? AND send_inflight IS NULL",
    )
    .bind(id)
    .bind(claim)
    .execute(pool)
    .await?;
    Ok(())
}

/// The owner-rule recheck and the post of a row this sender holds the claim on.
async fn post_claimed(
    pool: &SqlitePool,
    id: i64,
    session: &SessionKey,
    claim: &str,
) -> Result<Option<PostedMessage>> {
    let chunked = session.platform.eq_ignore_ascii_case("slack")
        || session
            .platform
            .eq_ignore_ascii_case(super::telegram::PLATFORM);
    if chunked && !has_test_transport() {
        return post_slack_chunks(pool, id, session, claim).await;
    }
    let Some(text) = crate::report_gate::prepare_delivery(pool, id).await? else {
        return Ok(None);
    };
    publish_posted(session, &text).await
}

type ChunkRow = (
    String,
    Option<String>,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn decode<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T> {
    serde_json::from_str(raw).map_err(|error| crate::HubError::message(error.to_string()))
}

/// Posts a claimed Slack or Telegram row chunk by chunk with durable progress (see
/// [`deliver_stored_posted`]), so a retry resumes after the last chunk posted. On Slack the
/// first chunk carries the row's blocks; on Telegram the row's `blocks_json` holds inline
/// keyboard rows, which go on the last part. The first chunk is the message the row's receipt
/// names.
async fn post_slack_chunks(
    pool: &SqlitePool,
    id: i64,
    session: &SessionKey,
    claim: &str,
) -> Result<Option<PostedMessage>> {
    use super::slack::SlackSend;
    let telegram = session
        .platform
        .eq_ignore_ascii_case(super::telegram::PLATFORM);
    let (_, stored, done, blocks, channel, ts): ChunkRow = sqlx::query_as(
        "SELECT text, send_chunks_json, send_chunks_done, blocks_json, posted_channel, posted_ts
           FROM chat_outbox WHERE id = ?",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    let blocks: Option<serde_json::Value> = blocks.as_deref().map(decode).transpose()?;
    let chunks: Vec<String> = match stored.filter(|_| done > 0) {
        // Part of the row is already in Slack: finish exactly what was started.
        Some(stored) => decode(&stored)?,
        None => {
            let Some(text) = crate::report_gate::prepare_delivery(pool, id).await? else {
                return Ok(None);
            };
            // The chunks are stored and replayed as is, so they are cut from the masked text.
            let text = crate::outbound_redact::redact(&text);
            let mut chunks = if telegram {
                super::telegram::split_message(&text)
            } else if blocks.is_some() {
                vec![text.clone()]
            } else {
                super::slack::outbox_chunks(&text)
            };
            if chunks.is_empty() {
                chunks.push(text);
            }
            let encoded = serde_json::to_string(&chunks)
                .map_err(|error| crate::HubError::message(error.to_string()))?;
            sqlx::query(
                "UPDATE chat_outbox SET send_chunks_json = ?, send_chunks_done = 0
                WHERE id = ? AND send_claim = ?",
            )
            .bind(encoded)
            .bind(id)
            .bind(claim)
            .execute(pool)
            .await?;
            chunks
        }
    };
    let mut first = (done > 0).then(|| PostedMessage {
        channel: channel.unwrap_or_else(|| session.channel_id.clone()),
        ts,
    });
    for (index, chunk) in chunks
        .iter()
        .enumerate()
        .skip(usize::try_from(done).unwrap_or(0))
    {
        use crate::report_gate::ParentPolicy;
        match crate::report_gate::check_parent_policy(pool, id).await? {
            ParentPolicy::Muted { .. } | ParentPolicy::Cancelled => return Ok(None),
            ParentPolicy::Deferred { .. } => {
                let due: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM report_digest_deliveries WHERE outbox_id=?) OR COALESCE(julianday(report_not_before)<=julianday(?),0) FROM chat_outbox WHERE id=?")
                    .bind(id).bind(now_rfc3339()).bind(id).fetch_one(pool).await?;
                if !due {
                    return Ok(None);
                }
            }
            ParentPolicy::Allowed | ParentPolicy::Ungated => {}
        }
        let marked = sqlx::query(
            "UPDATE chat_outbox SET send_inflight = ?, send_claim_until = ?
              WHERE id = ? AND send_claim = ? AND send_inflight IS NULL AND send_uncertain_at IS NULL
                AND delivered_at IS NULL AND send_chunks_done = ?",
        )
        .bind(index as i64)
        .bind((chrono::Utc::now() + OUTBOX_SEND_LEASE).to_rfc3339())
        .bind(id).bind(claim).bind(index as i64)
        .execute(pool).await?.rows_affected();
        if marked != 1 {
            uncertain_chunk(pool, id, "chunk claim fence lost before posting").await?;
            return Err(crate::HubError::message(
                "outbox send claim was lost before posting",
            ));
        }
        let sent = if telegram {
            let keyboard = blocks
                .as_ref()
                .and_then(serde_json::Value::as_array)
                .filter(|rows| !rows.is_empty() && index + 1 == chunks.len());
            super::telegram::post_part(session, chunk, keyboard.map(Vec::as_slice)).await
        } else {
            let card = if index == 0 { blocks.clone() } else { None };
            super::slack::post_chunk(session, chunk, card).await
        };
        match sent {
            SlackSend::Posted(receipt) => {
                record_chunk(pool, id, claim, index as i64, &receipt).await?;
                if index == 0 {
                    first = Some(receipt);
                }
            }
            SlackSend::NotSent => {
                clear_inflight(pool, id, claim).await?;
                return Ok(None);
            }
            SlackSend::Rejected(error) => {
                clear_inflight(pool, id, claim).await?;
                return Err(error);
            }
            SlackSend::Uncertain(error) => {
                uncertain_chunk(pool, id, &error.to_string()).await?;
                return Err(error);
            }
        }
    }
    let posted = first.unwrap_or_else(|| PostedMessage {
        channel: session.channel_id.clone(),
        ts: None,
    });
    let recorded = sqlx::query(
        "UPDATE chat_outbox SET delivered_at = ?, posted_channel = ?, posted_ts = ?,
            send_claim = NULL, send_claim_until = NULL
          WHERE id = ? AND delivered_at IS NULL AND send_claim = ?
            AND send_uncertain_at IS NULL AND send_inflight IS NULL AND send_chunks_done = ?",
    )
    .bind(now_rfc3339())
    .bind(&posted.channel)
    .bind(&posted.ts)
    .bind(id)
    .bind(claim)
    .bind(chunks.len() as i64)
    .execute(pool)
    .await?
    .rows_affected();
    if recorded != 1 {
        uncertain_chunk(pool, id, "completion fence lost").await?;
        return Err(crate::HubError::message("outbox completion fence lost"));
    }
    if recorded == 1 && !telegram {
        let text: String = sqlx::query_scalar("SELECT text FROM chat_outbox WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await?;
        super::slack::finish_outbox_post(session, &text, blocks.is_none()).await;
        // The supervisor's own turn replies are already in its conversation; only what the hub
        // posted on its own (notices, alerts, reports) is mirrored back as context. The row is
        // already posted, so a failure here only skips the mirror.
        let turn_reply: Result<bool> = sqlx::query_scalar(
            "SELECT direct OR EXISTS(SELECT 1 FROM report_delivery_parts p
                WHERE p.outbox_id = chat_outbox.id
                  AND json_extract(p.report_json, '$.source') IN ('slack_turn', 'kibitzer'))
               FROM chat_outbox WHERE id = ?",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .map_err(Into::into);
        let mirrored = match turn_reply {
            Ok(true) => Ok(false),
            Ok(false) => {
                crate::mirror::mirror_hub_delivery(
                    pool,
                    &session.platform,
                    &posted.channel,
                    session.thread_id.as_deref(),
                    (!session.user_id.is_empty()).then_some(session.user_id.as_str()),
                    &text,
                    "hub:outbox",
                )
                .await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = mirrored {
            tracing::warn!(%error, outbox_id = id, channel = %posted.channel, "hub outbox delivery was not mirrored to session");
        }
    }
    Ok(Some(posted))
}

async fn uncertain_chunk(pool: &SqlitePool, id: i64, error: &str) -> Result<()> {
    // Only add uncertainty, never overwrite a newer attempt's receipt or progress.
    sqlx::query("UPDATE chat_outbox SET send_uncertain_at = COALESCE(send_uncertain_at, ?),
        send_uncertain_error = COALESCE(send_uncertain_error, ?) WHERE id = ? AND delivered_at IS NULL")
        .bind(now_rfc3339()).bind(error).bind(id).execute(pool).await?;
    Ok(())
}

async fn record_chunk(
    pool: &SqlitePool,
    id: i64,
    claim: &str,
    index: i64,
    receipt: &PostedMessage,
) -> Result<()> {
    // Receipt and progress share one atomic fence: neither survives without the other.
    let recorded = sqlx::query(
        "UPDATE chat_outbox SET
        posted_channel = CASE WHEN ? = 0 THEN ? ELSE posted_channel END,
        posted_ts = CASE WHEN ? = 0 THEN ? ELSE posted_ts END,
        send_chunks_done = ?, send_inflight = NULL
        WHERE id = ? AND send_claim = ? AND send_inflight = ? AND send_chunks_done = ?
          AND send_uncertain_at IS NULL AND delivered_at IS NULL",
    )
    .bind(index)
    .bind(&receipt.channel)
    .bind(index)
    .bind(&receipt.ts)
    .bind(index + 1)
    .bind(id)
    .bind(claim)
    .bind(index)
    .bind(index)
    .execute(pool)
    .await;
    match recorded {
        Ok(result) if result.rows_affected() == 1 => Ok(()),
        Ok(_) => {
            uncertain_chunk(pool, id, "chunk attempt fence lost after posting").await?;
            Err(crate::HubError::message("outbox chunk attempt fence lost"))
        }
        Err(error) => {
            uncertain_chunk(pool, id, &error.to_string()).await?;
            Err(error.into())
        }
    }
}

async fn clear_inflight(pool: &SqlitePool, id: i64, claim: &str) -> Result<()> {
    let cleared = sqlx::query(
        "UPDATE chat_outbox SET send_inflight = NULL
        WHERE id = ? AND send_claim = ? AND send_uncertain_at IS NULL",
    )
    .bind(id)
    .bind(claim)
    .execute(pool)
    .await?
    .rows_affected();
    if cleared != 1 {
        uncertain_chunk(pool, id, "chunk rejection fence lost").await?;
        return Err(crate::HubError::message(
            "outbox chunk rejection fence lost",
        ));
    }
    Ok(())
}

/// Retry pacing for an undelivered row. The send claim, not this delay, excludes other senders.
pub const OUTBOX_SETTLE: chrono::Duration = chrono::Duration::minutes(2);

/// How long an undelivered message is retried.
pub const OUTBOX_MAX_AGE: chrono::Duration = chrono::Duration::hours(24);
/// How long an undelivered owner report is retried; other rows end after the drain's `max_age`.
const REPORT_MAX_AGE: chrono::Duration = chrono::Duration::days(7);

/// The periodic retry of the outbox on every platform: [`drain`].
/// The owner delivery tick first calls `owner_alert::repair_orphaned_obligations` to cancel
/// expired owner alerts, suppress their obligations, and queue one summary per expired batch.
pub async fn flush_stale(
    pool: &SqlitePool,
    settle: chrono::Duration,
    max_age: chrono::Duration,
) -> Result<u64> {
    drain(pool, None, settle, max_age).await
}

/// Posts every due row of `platform` (all of them when `None`): older than `settle`, past the
/// wait its last failure earned. A row still undelivered after `max_age` (an owner report:
/// [`REPORT_MAX_AGE`]) ends as failed, which health reports; no row is dropped silently.
pub async fn drain(
    pool: &SqlitePool,
    platform: Option<&str>,
    settle: chrono::Duration,
    max_age: chrono::Duration,
) -> Result<u64> {
    let now = chrono::Utc::now();
    expire(pool, max_age, now).await?;
    Ok(post_rows(pool, due(pool, platform, settle, now).await?).await)
}

async fn expire(
    pool: &SqlitePool,
    max_age: chrono::Duration,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
    let expired = sqlx::query(
        "UPDATE chat_outbox SET failed_at = ?, failure = COALESCE(failure, 'EXPIRED')
          WHERE delivered_at IS NULL AND cancelled_at IS NULL AND failed_at IS NULL
            AND send_uncertain_at IS NULL AND send_claim IS NULL
            AND julianday(COALESCE(report_not_before, created_at)) < julianday(
                CASE WHEN EXISTS (SELECT 1 FROM report_delivery_parts p
                                   WHERE p.outbox_id = chat_outbox.id)
                     THEN ? ELSE ? END)",
    )
    .bind(now.to_rfc3339())
    .bind((now - REPORT_MAX_AGE.max(max_age)).to_rfc3339())
    .bind((now - max_age).to_rfc3339())
    .execute(pool)
    .await?
    .rows_affected();
    if expired > 0 {
        tracing::error!(
            expired,
            "messages were not delivered within their retry window"
        );
    }
    Ok(())
}

pub(crate) async fn due(
    pool: &SqlitePool,
    platform: Option<&str>,
    settle: chrono::Duration,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<(i64, String, String)>> {
    Ok(sqlx::query_as(
        "SELECT id, session_key, text FROM chat_outbox
          WHERE delivered_at IS NULL AND cancelled_at IS NULL AND failed_at IS NULL
            AND (? IS NULL OR platform = ?)
            AND julianday(COALESCE(report_not_before, created_at)) <= julianday(?)
            AND (send_next_at IS NULL OR julianday(send_next_at) <= julianday(?))
          ORDER BY id",
    )
    .bind(platform)
    .bind(platform)
    .bind((now - settle).to_rfc3339())
    .bind(now.to_rfc3339())
    .fetch_all(pool)
    .await?)
}

pub async fn pending(pool: &SqlitePool) -> Result<Vec<(i64, String, String)>> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id, session_key, text FROM chat_outbox
          WHERE delivered_at IS NULL AND cancelled_at IS NULL AND failed_at IS NULL ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn mark_delivered(pool: &SqlitePool, id: i64) -> Result<()> {
    sqlx::query("UPDATE chat_outbox SET delivered_at = ? WHERE id = ?")
        .bind(now_rfc3339())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Records a reply without a platform transport. Used by `chat.reply` when Slack is not connected.
pub struct OutboxOutbound {
    pub pool: SqlitePool,
}

#[async_trait::async_trait]
impl Outbound for OutboxOutbound {
    async fn send(&self, _session: &SessionKey, _text: &str) -> Result<()> {
        Ok(())
    }
}

/// omo-gateway's intentional silence tokens (`[SILENT]`, `NO_REPLY`, "(no response)", "…").
pub fn is_explicit_silence(text: &str) -> bool {
    static NARRATION: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    const SENTINELS: &[&str] = &["[SILENT]", "SILENT", "NO_REPLY", "NO REPLY"];
    let stripped = text.trim();
    if stripped.is_empty() || stripped.chars().count() > 64 {
        return false;
    }
    let normalize = |value: &str| {
        value
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_uppercase()
    };
    if SENTINELS.contains(&normalize(stripped).as_str()) {
        return true;
    }
    let edge = stripped.trim_matches(|c: char| c.is_ascii_punctuation() && c != '[' && c != ']');
    if !edge.is_empty() && SENTINELS.contains(&normalize(edge).as_str()) {
        return true;
    }
    NARRATION
        .get_or_init(|| {
            regex::Regex::new(
                r"(?i)^[\s*_~`]*\(?\s*(silent|silence|no\s+response|no\s+reply)\s*\.?\)?[\s*_~`]*$|^[\s*_~`]*[\x{1f507}\.\x{2026}]+[\s*_~`]*$",
            )
            .expect("valid silence regex")
        })
        .is_match(stripped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stored_delivery_obeys_a_mute_received_after_admission() {
        let pool = crate::storage::memory().await.unwrap();
        let session = SessionKey::new("slack", None::<String>, "C1", None::<String>, "U1");
        let report = crate::report_gate::Report::new(
            "mail",
            "mail",
            "inbox:mail",
            crate::report_gate::Salience::Action,
            "확인이 필요한 메일입니다.",
        );
        let id = crate::report_gate::queue(&pool, &session.storage_key(), &report, false)
            .await
            .unwrap()
            .1
            .unwrap();
        let scope = crate::report_rules::scope_from_alert("mail", None, None, Some("inbox:mail"));
        crate::report_rules::record(
            &pool,
            &scope,
            crate::report_rules::Effect::Mute,
            "stop",
            None,
        )
        .await
        .unwrap();
        assert!(
            deliver_stored_posted(&pool, id, &session.storage_key(), &report.body)
                .await
                .unwrap()
                .is_none()
        );
        let cancelled: bool = sqlx::query_scalar("SELECT cancelled_at IS NOT NULL AND delivered_at IS NULL FROM chat_outbox WHERE id = ?")
            .bind(id).fetch_one(&pool).await.unwrap();
        assert!(cancelled);
        assert!(pending(&pool).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_reply_is_stored_and_does_not_need_a_screen() {
        let pool = crate::storage::memory().await.unwrap();
        let session = SessionKey::new("slack", None::<String>, "C1", None::<String>, "U1");
        let id = chat_reply(&pool, &session, "shipped", None).await.unwrap();
        let queued = pending(&pool).await.unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].0, id);
        assert_eq!(queued[0].2, "shipped");
        mark_delivered(&pool, id).await.unwrap();
        assert!(pending(&pool).await.unwrap().is_empty());
    }

    /// Slack blocks and Telegram keyboard rows are different formats: a row keeps them only
    /// while it stays on the platform they were written for.
    #[tokio::test]
    async fn a_readdressed_row_keeps_its_buttons_only_on_the_same_platform() {
        let pool = crate::storage::memory().await.unwrap();
        let on = |platform: &str, channel: &str| {
            SessionKey::new(platform, None::<String>, channel, None::<String>, "owner")
        };
        let slack_card = r#"[{"type":"actions","elements":[]}]"#;
        let telegram_card = r#"[[{"text":"Yes","callback_data":"a"}]]"#;
        for (from, to, card, kept) in [
            ("telegram", "slack", telegram_card, None),
            ("slack", "telegram", slack_card, None),
            ("slack", "slack", slack_card, Some(slack_card)),
            ("telegram", "telegram", telegram_card, Some(telegram_card)),
        ] {
            let mut conn = pool.acquire().await.unwrap();
            let id = enqueue(&mut conn, &on(from, "111"), "approve?", false)
                .await
                .unwrap();
            sqlx::query("UPDATE chat_outbox SET blocks_json = ? WHERE id = ?")
                .bind(card)
                .bind(id)
                .execute(&mut *conn)
                .await
                .unwrap();
            drop(conn);
            readdress(&pool, id, &on(to, "222")).await.unwrap();
            let row: (String, String, Option<String>) = sqlx::query_as(
                "SELECT session_key, platform, blocks_json FROM chat_outbox WHERE id = ?",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(
                row,
                (
                    on(to, "222").storage_key(),
                    to.to_owned(),
                    kept.map(str::to_owned)
                ),
                "{from} to {to}"
            );
        }
    }

    struct Counting(std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl Outbound for Counting {
        async fn send(&self, _session: &SessionKey, _text: &str) -> Result<()> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    /// The lease is asked right before the transport: a standby leaves the row queued and the
    /// transport untouched; the holder's flush then posts it once.
    #[tokio::test]
    async fn a_standby_reply_stays_queued_and_the_holder_posts_it() {
        let pool = crate::storage::memory().await.unwrap();
        let session = SessionKey::new("slack", None::<String>, "C1", None::<String>, "U1");
        let transport = Arc::new(Counting(std::sync::atomic::AtomicUsize::new(0)));
        let standby: crate::holder::HolderGate = Arc::new(|| false);
        let holder: crate::holder::HolderGate = Arc::new(|| true);
        with_transport(transport.clone(), async {
            crate::holder::scope(standby, chat_reply(&pool, &session, "shipped", None))
                .await
                .unwrap();
        })
        .await;
        assert_eq!(transport.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            pending(&pool).await.unwrap().len(),
            1,
            "queued for the holder"
        );
        let flushed = with_transport(
            transport.clone(),
            crate::holder::scope(holder, flush_pending(&pool)),
        )
        .await
        .unwrap();
        assert_eq!(flushed, 1);
        assert_eq!(transport.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(pending(&pool).await.unwrap().is_empty());
    }

    /// A notice queued before an owner is configured carries the placeholder channel. It is not
    /// tried there; it waits and goes out once the owner's chat is known.
    #[tokio::test]
    async fn a_notice_without_an_owner_waits_until_one_is_configured() {
        let pool = crate::storage::memory().await.unwrap();
        let unset = SessionKey::new(
            "slack",
            None::<String>,
            UNADDRESSED,
            None::<String>,
            UNADDRESSED,
        );
        let owner = SessionKey::new("slack", None::<String>, "U1", None::<String>, "U1");
        let transport = Arc::new(Counting(std::sync::atomic::AtomicUsize::new(0)));
        with_transport(transport.clone(), async {
            let posted = queue_and_post(&pool, &unset, "needs you").await.unwrap();
            assert!(posted.is_none());
            assert_eq!(transport.0.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(pending(&pool).await.unwrap().len(), 1, "still queued");
            note_owner_address(&pool, &owner.storage_key())
                .await
                .unwrap();
            assert_eq!(flush_pending(&pool).await.unwrap(), 1);
        })
        .await;
        assert_eq!(transport.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(pending(&pool).await.unwrap().is_empty());
    }

    /// A stand-in Slack Web API whose `chat.postMessage` reports its arrival, then waits for
    /// the test to release it, and answers ok or a failure.
    #[cfg(feature = "hub-slack")]
    #[derive(Clone)]
    struct HeldSlack {
        posts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        arrived: tokio::sync::mpsc::UnboundedSender<()>,
        release: std::sync::Arc<tokio::sync::Semaphore>,
        fail: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    #[cfg(feature = "hub-slack")]
    async fn held_slack_post(
        axum::extract::State(slack): axum::extract::State<HeldSlack>,
        axum::extract::Path(method): axum::extract::Path<String>,
    ) -> axum::Json<serde_json::Value> {
        if method != "chat.postMessage" {
            return axum::Json(serde_json::json!({"ok": true}));
        }
        slack
            .posts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _ = slack.arrived.send(());
        slack.release.acquire().await.unwrap().forget();
        if slack.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return axum::Json(serde_json::json!({"ok": false, "error": "ratelimited"}));
        }
        axum::Json(serde_json::json!({"ok": true, "channel": "C1", "ts": "1.1"}))
    }

    #[cfg(feature = "hub-slack")]
    async fn held_slack() -> (String, HeldSlack, tokio::sync::mpsc::UnboundedReceiver<()>) {
        let (arrived, arrivals) = tokio::sync::mpsc::unbounded_channel();
        let slack = HeldSlack {
            posts: Default::default(),
            arrived,
            release: std::sync::Arc::new(tokio::sync::Semaphore::new(0)),
            fail: Default::default(),
        };
        let app = axum::Router::new()
            .route("/{method}", axum::routing::post(held_slack_post))
            .with_state(slack.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (base, slack, arrivals)
    }

    #[cfg(feature = "hub-slack")]
    async fn stored_row(pool: &SqlitePool, key: &str) -> i64 {
        sqlx::query("INSERT INTO chat_outbox(session_key, platform, text, created_at) VALUES(?, 'slack', 'notice', ?)")
            .bind(key).bind(now_rfc3339()).execute(pool).await.unwrap().last_insert_rowid()
    }

    #[cfg(feature = "hub-slack")]
    const HELD_SLACK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

    #[tokio::test]
    #[cfg(feature = "hub-slack")]
    async fn overlapping_deliveries_of_one_row_post_it_once() {
        let pool = crate::storage::memory().await.unwrap();
        let key =
            SessionKey::new("slack", None::<String>, "C1", None::<String>, "U1").storage_key();
        let id = stored_row(&pool, &key).await;
        let (base, slack, mut arrivals) = held_slack().await;
        let first = tokio::spawn(super::super::slack::with_test_api(
            base.clone(),
            "xoxb-test".into(),
            {
                let (pool, key) = (pool.clone(), key.clone());
                async move { deliver_stored_posted(&pool, id, &key, "notice").await }
            },
        ));
        tokio::time::timeout(HELD_SLACK_WAIT, arrivals.recv())
            .await
            .expect("the first post reached Slack")
            .unwrap();
        // The first post is in flight: a retry pass and a direct post both leave the row alone.
        let overlapping = tokio::time::timeout(
            HELD_SLACK_WAIT,
            super::super::slack::with_test_api(base, "xoxb-test".into(), async {
                (
                    deliver_stored_posted(&pool, id, &key, "notice")
                        .await
                        .unwrap(),
                    flush_pending(&pool).await.unwrap(),
                )
            }),
        )
        .await
        .expect("overlapping senders return without a second HTTP post");
        assert_eq!(overlapping, (None, 0));
        slack.release.add_permits(1);
        let posted = tokio::time::timeout(HELD_SLACK_WAIT, first)
            .await
            .expect("the first post finished")
            .unwrap()
            .unwrap();
        assert_eq!(
            posted,
            Some(PostedMessage {
                channel: "C1".into(),
                ts: Some("1.1".into())
            })
        );
        assert_eq!(slack.posts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(pending(&pool).await.unwrap().is_empty());
    }

    #[tokio::test]
    #[cfg(feature = "hub-slack")]
    async fn a_failed_post_releases_the_row_for_retry() {
        let pool = crate::storage::memory().await.unwrap();
        let key =
            SessionKey::new("slack", None::<String>, "C1", None::<String>, "U1").storage_key();
        let id = stored_row(&pool, &key).await;
        let (base, slack, _arrivals) = held_slack().await;
        slack.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        slack.release.add_permits(2);
        super::super::slack::with_test_api(base, "xoxb-test".into(), async {
            assert!(deliver_stored_posted(&pool, id, &key, "notice")
                .await
                .is_err());
            let claimed: bool =
                sqlx::query_scalar("SELECT send_claim IS NOT NULL FROM chat_outbox WHERE id = ?")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert!(!claimed);
            assert_eq!(pending(&pool).await.unwrap().len(), 1);
            slack.fail.store(false, std::sync::atomic::Ordering::SeqCst);
            assert!(deliver_stored_posted(&pool, id, &key, "notice")
                .await
                .unwrap()
                .is_some());
        })
        .await;
        assert_eq!(slack.posts.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(pending(&pool).await.unwrap().is_empty());
    }

    #[tokio::test]
    #[cfg(feature = "hub-slack")]
    async fn http_delivery_receipt_binds_owner_feedback_to_new_inbox_items() {
        use crate::owner_alert::{alert_report, PendingAlert};
        use crate::report_gate::{queue, Decision};
        for source in ["mail", "kakao", "imessage"] {
            let pool = crate::storage::memory().await.unwrap();
            let key =
                SessionKey::new("slack", None::<String>, "C1", None::<String>, "U1").storage_key();
            let alert = PendingAlert {
                item_id: "first".into(),
                source: source.into(),
                author: Some("Service <notify@example.com>".into()),
                title: Some("Your code 483920 for sign-in".into()),
                snippet: "Your code 483920 for sign-in".into(),
                link: None,
                room_type: Some("DirectChat".into()),
                ..Default::default()
            };
            let prefilter = crate::inbox_prefilter::PrefilterRules::default();
            // One brief for every source: only mail reads it, and a mail brief that names an
            // action keeps this conversation a live alert rather than a digest line.
            let brief = crate::mail_brief::Brief {
                summary: "a sign-in code".into(),
                action: Some("use the code".into()),
            };
            let report = alert_report(&alert, Some(&brief), &prefilter);
            let (decision, id) = queue(&pool, &key, &report, false).await.unwrap();
            assert_eq!(decision, Decision::Sent);
            let (base, slack, _arrivals) = held_slack().await;
            slack.release.add_permits(1);
            let posted = tokio::time::timeout(
                HELD_SLACK_WAIT,
                super::super::slack::with_test_api(
                    base,
                    "xoxb-test".into(),
                    deliver_stored_posted(&pool, id.unwrap(), &key, &report.body),
                ),
            )
            .await
            .unwrap()
            .unwrap()
            .unwrap();
            crate::report_feedback::posted_from_outbox(&pool, id.unwrap(), &posted)
                .await
                .unwrap();
            assert_eq!(slack.posts.load(std::sync::atomic::Ordering::SeqCst), 1);
            crate::report_feedback::handle_owner_message(
                &pool,
                &crate::judge::Judge::forced("mute_kind"),
                "slack",
                &posted.channel,
                posted.ts.as_deref(),
                "이거 그만 보내",
            )
            .await
            .unwrap()
            .unwrap();
            let next = PendingAlert {
                item_id: "second".into(),
                title: Some("Your code 791362 for sign-in".into()),
                ..alert.clone()
            };
            assert_eq!(
                queue(
                    &pool,
                    &key,
                    &alert_report(&next, Some(&brief), &prefilter),
                    false
                )
                .await
                .unwrap()
                .0,
                Decision::Muted
            );
            let unrelated = PendingAlert {
                item_id: "payment".into(),
                title: Some("Payment approval required".into()),
                ..alert
            };
            assert_eq!(
                queue(
                    &pool,
                    &key,
                    &alert_report(&unrelated, Some(&brief), &prefilter),
                    false
                )
                .await
                .unwrap()
                .0,
                Decision::Sent
            );
            crate::report_feedback::handle_owner_message(
                &pool,
                &crate::judge::Judge::forced("send_kind"),
                "slack",
                &posted.channel,
                posted.ts.as_deref(),
                "이건 다시 보내",
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(
                queue(
                    &pool,
                    &key,
                    &alert_report(&next, Some(&brief), &prefilter),
                    false
                )
                .await
                .unwrap()
                .0,
                Decision::Sent
            );
        }
    }

    /// A gated owner answer (the shape `slack_turn` queues) long and formatted enough to need
    /// several Slack messages.
    #[cfg(feature = "hub-slack")]
    async fn queued_answer(pool: &SqlitePool, key: &str) -> (i64, String) {
        let lines: Vec<String> = (0..400)
            .map(|i| format!("{i}번째 항목을 확인했습니다."))
            .collect();
        let body = format!(
            "**완료** 자세한 내용은 [문서](https://x.y)를 보세요.\n{}",
            lines.join("\n")
        );
        let mut report = crate::report_gate::Report::new(
            "answer",
            "slack_turn",
            "turn:answer",
            crate::report_gate::Salience::Result,
            &body,
        );
        report.reply_to_owner = true;
        let (decision, id) = crate::report_gate::queue(pool, key, &report, false)
            .await
            .unwrap();
        assert_eq!(decision, crate::report_gate::Decision::Sent);
        (id.unwrap(), body)
    }

    #[cfg(feature = "hub-slack")]
    fn chunk_posts(calls: &super::super::slack_web::mock::Calls) -> Vec<serde_json::Value> {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _)| method == "chat.postMessage")
            .map(|(_, body)| body.clone())
            .collect()
    }

    #[cfg(feature = "hub-slack")]
    fn ok_post(ts: &str) -> serde_json::Value {
        serde_json::json!({"ok": true, "channel": "C1", "ts": ts})
    }

    #[tokio::test]
    #[cfg(feature = "hub-slack")]
    async fn a_gated_answer_posts_as_rendered_mrkdwn_chunks() {
        let pool = crate::storage::memory().await.unwrap();
        let key =
            SessionKey::new("slack", None::<String>, "C1", Some("100.1"), "owner").storage_key();
        let (id, body) = queued_answer(&pool, &key).await;
        let expected = super::super::mrkdwn::render(&body);
        assert!(expected.len() > 1, "the fixture must need several messages");
        let (base, calls) = super::super::slack_web::mock::serve("B1").await;
        let posted = super::super::slack::with_test_api(
            base,
            "xoxb-test".into(),
            deliver_stored_posted(&pool, id, &key, &body),
        )
        .await
        .unwrap()
        .unwrap();
        let posts = chunk_posts(&calls);
        let texts: Vec<&str> = posts
            .iter()
            .map(|post| post["text"].as_str().unwrap())
            .collect();
        assert_eq!(texts, expected);
        assert!(
            texts[0].starts_with("*완료* 자세한 내용은 <https://x.y|문서>"),
            "{}",
            texts[0]
        );
        assert!(texts
            .iter()
            .all(|text| text.len() <= super::super::mrkdwn::MESSAGE_LIMIT));
        assert!(posts
            .iter()
            .all(|post| post["channel"] == "C1" && post["thread_ts"] == "100.1"));
        // The receipt names the first message, the one an owner reply or reaction points at.
        assert_eq!(posted.ts.as_deref(), Some("1700000000.000001"));
        let status = crate::control::report_status_reply(&pool, id).await;
        assert_eq!(status["delivery"], "delivered");
        assert_eq!(status["ts"], "1700000000.000001");
        assert_eq!(status["chunks_posted"], expected.len());
        assert_eq!(status["chunks_total"], expected.len());
    }

    #[tokio::test]
    #[cfg(feature = "hub-slack")]
    async fn a_rejected_later_chunk_resumes_without_reposting_earlier_chunks() {
        let pool = crate::storage::memory().await.unwrap();
        let key =
            SessionKey::new("slack", None::<String>, "C1", None::<String>, "owner").storage_key();
        let (id, body) = queued_answer(&pool, &key).await;
        let expected = super::super::mrkdwn::render(&body);
        assert!(expected.len() >= 3);
        let (base, calls) = super::super::slack_web::mock::serve_scripted(
            "B1",
            vec![(
                "chat.postMessage",
                vec![
                    ok_post("1.1"),
                    ok_post("1.2"),
                    serde_json::json!({"ok": false, "error": "ratelimited"}),
                    ok_post("1.3"),
                ],
            )],
        )
        .await;
        super::super::slack::with_test_api(base, "xoxb-test".into(), async {
            // Slack refused the third chunk: certainly not posted, so the row stays retryable.
            assert!(deliver_stored_posted(&pool, id, &key, &body).await.is_err());
            let status = crate::control::report_status_reply(&pool, id).await;
            assert_eq!(status["delivery"], "pending");
            assert_eq!(status["chunks_posted"], 2);
            assert_eq!(status["ts"], "1.1");
            let retried = deliver_stored_posted(&pool, id, &key, &body)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                retried,
                PostedMessage {
                    channel: "C1".into(),
                    ts: Some("1.1".into())
                }
            );
        })
        .await;
        let texts: Vec<String> = chunk_posts(&calls)
            .iter()
            .map(|post| post["text"].as_str().unwrap().to_owned())
            .collect();
        // Chunks 0 and 1 once, chunk 2 twice (refused, then posted), the rest once.
        let mut want = expected[..3].to_vec();
        want.extend_from_slice(&expected[2..]);
        assert_eq!(texts, want);
        let status = crate::control::report_status_reply(&pool, id).await;
        assert_eq!(status["delivery"], "delivered");
        assert_eq!(status["chunks_posted"], expected.len());
        assert!(pending(&pool).await.unwrap().is_empty());
    }

    #[tokio::test]
    #[cfg(feature = "hub-slack")]
    async fn a_mute_after_partial_delivery_blocks_remaining_chunks() {
        let pool = crate::storage::memory().await.unwrap();
        let key =
            SessionKey::new("slack", None::<String>, "C1", None::<String>, "owner").storage_key();
        let (id, body) = queued_answer(&pool, &key).await;
        let (base, calls) = super::super::slack_web::mock::serve_scripted(
            "B1",
            vec![(
                "chat.postMessage",
                vec![
                    ok_post("1.1"),
                    serde_json::json!({"ok":false,"error":"ratelimited"}),
                ],
            )],
        )
        .await;
        super::super::slack::with_test_api(base, "xoxb-test".into(), async {
            assert!(deliver_stored_posted(&pool, id, &key, &body).await.is_err());
            let scope = crate::report_rules::scope_from_alert(
                "slack_turn",
                None,
                None,
                Some("turn:answer"),
            );
            crate::report_rules::record(
                &pool,
                &scope,
                crate::report_rules::Effect::Mute,
                "stop",
                None,
            )
            .await
            .unwrap();
            assert!(deliver_stored_posted(&pool, id, &key, &body)
                .await
                .unwrap()
                .is_none());
        })
        .await;
        assert_eq!(chunk_posts(&calls).len(), 2);
    }

    #[tokio::test]
    #[cfg(feature = "hub-slack")]
    async fn an_ambiguous_post_is_held_uncertain_and_never_retried() {
        for ambiguous in [
            serde_json::json!({"ok": false, "error": "internal_error"}),
            serde_json::json!({"unexpected": true}),
        ] {
            let pool = crate::storage::memory().await.unwrap();
            let key = SessionKey::new("slack", None::<String>, "C1", None::<String>, "owner")
                .storage_key();
            let (id, body) = queued_answer(&pool, &key).await;
            let (base, calls) = super::super::slack_web::mock::serve_scripted(
                "B1",
                vec![(
                    "chat.postMessage",
                    vec![ok_post("1.1"), ambiguous, ok_post("1.2")],
                )],
            )
            .await;
            super::super::slack::with_test_api(base, "xoxb-test".into(), async {
                assert!(deliver_stored_posted(&pool, id, &key, &body).await.is_err());
                // Every automatic sender leaves the uncertain row alone.
                assert_eq!(flush_pending(&pool).await.unwrap(), 0);
                assert_eq!(
                    flush_stale(&pool, chrono::Duration::zero(), chrono::Duration::days(1))
                        .await
                        .unwrap(),
                    0
                );
                assert!(deliver_stored_posted(&pool, id, &key, &body)
                    .await
                    .unwrap()
                    .is_none());
            })
            .await;
            assert_eq!(chunk_posts(&calls).len(), 2, "no chunk was posted again");
            let status = crate::control::report_status_reply(&pool, id).await;
            assert_eq!(status["delivery"], "uncertain");
            assert_eq!(status["chunks_posted"], 1);
            assert_eq!(status["ts"], "1.1");
            assert!(status["uncertain_since"].is_string());
        }
    }

    #[tokio::test]
    #[cfg(feature = "hub-slack")]
    async fn a_refused_connection_never_reached_slack_and_stays_retryable() {
        let pool = crate::storage::memory().await.unwrap();
        let key =
            SessionKey::new("slack", None::<String>, "C1", None::<String>, "owner").storage_key();
        let id = stored_row(&pool, &key).await;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        drop(listener);
        super::super::slack::with_test_api(base, "xoxb-test".into(), async {
            assert!(deliver_stored_posted(&pool, id, &key, "notice")
                .await
                .is_err());
        })
        .await;
        let status = crate::control::report_status_reply(&pool, id).await;
        assert_eq!(status["delivery"], "pending");
        let (claimed, inflight): (Option<String>, Option<i64>) =
            sqlx::query_as("SELECT send_claim, send_inflight FROM chat_outbox WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((claimed, inflight), (None, None));
    }

    #[tokio::test]
    #[cfg(feature = "hub-slack")]
    async fn posted_chunk_with_lost_bookkeeping_is_not_reposted() {
        let pool = crate::storage::memory().await.unwrap();
        let key =
            SessionKey::new("slack", None::<String>, "C1", None::<String>, "owner").storage_key();
        let (id, body) = queued_answer(&pool, &key).await;
        // Fail only the post's bookkeeping, not the uncertainty write.
        sqlx::query("CREATE TRIGGER lose_chunk_bookkeeping BEFORE UPDATE OF send_chunks_done ON chat_outbox
            WHEN NEW.send_chunks_done > OLD.send_chunks_done BEGIN SELECT RAISE(FAIL, 'lost bookkeeping'); END")
            .execute(&pool).await.unwrap();
        let (base, calls) = super::super::slack_web::mock::serve("B1").await;
        super::super::slack::with_test_api(base, "xoxb-test".into(), async {
            assert!(deliver_stored_posted(&pool, id, &key, &body).await.is_err());
            let state: (Option<String>, Option<i64>, i64, Option<String>, Option<String>) = sqlx::query_as(
                "SELECT send_claim, send_inflight, send_chunks_done, posted_ts, send_uncertain_at FROM chat_outbox WHERE id = ?")
                .bind(id).fetch_one(&pool).await.unwrap();
            assert!(state.0.is_some());
            assert_eq!(state.1, Some(0));
            assert_eq!(state.2, 0);
            assert_eq!(state.3, None); // Receipt and progress rolled back together.
            assert!(state.4.is_some());
            assert!(deliver_stored_posted(&pool, id, &key, &body).await.unwrap().is_none());
        }).await;
        assert_eq!(chunk_posts(&calls).len(), 1);
        let unfinished: bool =
            sqlx::query_scalar("SELECT delivered_at IS NULL FROM chat_outbox WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(unfinished);
    }

    #[tokio::test]
    #[cfg(feature = "hub-slack")]
    async fn stale_chunk_attempt_cannot_overwrite_newer_state() {
        let pool = crate::storage::memory().await.unwrap();
        let key =
            SessionKey::new("slack", None::<String>, "C1", None::<String>, "owner").storage_key();
        let id = stored_row(&pool, &key).await;
        let old = claim_send(&pool, id).await.unwrap().unwrap();
        sqlx::query(
            "UPDATE chat_outbox SET send_claim_until = '2000-01-01T00:00:00Z' WHERE id = ?",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        let new = claim_send(&pool, id).await.unwrap().unwrap();
        assert_ne!(old, new);
        sqlx::query(
            "UPDATE chat_outbox SET send_inflight = 1, send_chunks_done = 1,
            posted_channel = 'new-channel', posted_ts = 'new-ts' WHERE id = ?",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        let stale = PostedMessage {
            channel: "old-channel".into(),
            ts: Some("old-ts".into()),
        };
        assert!(record_chunk(&pool, id, &old, 0, &stale).await.is_err());
        let state: (String, i64, i64, String, String, bool, bool) = sqlx::query_as(
            "SELECT send_claim, send_inflight, send_chunks_done, posted_channel, posted_ts,
             send_uncertain_at IS NOT NULL, delivered_at IS NULL FROM chat_outbox WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            state,
            (new, 1, 1, "new-channel".into(), "new-ts".into(), true, true)
        );
    }

    #[tokio::test]
    #[cfg(feature = "hub-slack")]
    async fn unresolved_chunk_outcome_cannot_finalize() {
        let pool = crate::storage::memory().await.unwrap();
        let session = SessionKey::new("slack", None::<String>, "C1", None::<String>, "owner");
        let id = stored_row(&pool, &session.storage_key()).await;
        let claim = claim_send(&pool, id).await.unwrap().unwrap();
        sqlx::query(
            "UPDATE chat_outbox SET send_chunks_json = '[\"notice\"]', send_chunks_done = 1,
            send_uncertain_at = '2000-01-01T00:00:00Z' WHERE id = ?",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        assert!(post_slack_chunks(&pool, id, &session, &claim)
            .await
            .is_err());
        let state: (bool, bool, i64) = sqlx::query_as(
            "SELECT send_uncertain_at IS NOT NULL, delivered_at IS NULL, send_chunks_done FROM chat_outbox WHERE id = ?")
            .bind(id).fetch_one(&pool).await.unwrap();
        assert_eq!(state, (true, true, 1));
        assert!(claim_send(&pool, id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_sender_that_died_mid_post_leaves_the_row_uncertain() {
        let pool = crate::storage::memory().await.unwrap();
        let key =
            SessionKey::new("slack", None::<String>, "C1", None::<String>, "owner").storage_key();
        let id = sqlx::query("INSERT INTO chat_outbox(session_key, platform, text, created_at) VALUES(?, 'slack', 'notice', ?)")
            .bind(&key).bind(now_rfc3339()).execute(&pool).await.unwrap().last_insert_rowid();
        let expired = (chrono::Utc::now() - chrono::Duration::minutes(1)).to_rfc3339();
        sqlx::query("UPDATE chat_outbox SET send_claim = 'gone', send_claim_until = ?, send_inflight = 0 WHERE id = ?")
            .bind(expired).bind(id).execute(&pool).await.unwrap();
        // The lease expired, but the chunk it was posting has no recorded outcome.
        assert!(deliver_stored_posted(&pool, id, &key, "notice")
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            crate::control::report_status_reply(&pool, id).await["delivery"],
            "uncertain"
        );
    }
}
