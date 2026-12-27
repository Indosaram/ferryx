//! Where secretary messages go and how they get there, on the same paths a goal report takes
//! ([`crate::supervisor::goal_report`]): the app transcript for app, phone, CLI and MCP turns,
//! and the report gate plus the owner-alert outbox for a bound Slack, Discord or Telegram
//! conversation (posted now when a transport takes it, retried by the outbox otherwise).
//!
//! Every delivery claims its occurrence ([`super::store::claim_in`]) so a restart never says the
//! same thing twice: a chat delivery is queued in the same write as the claim; an app delivery
//! is written first under its own idempotent request id and claimed after, so a crash between
//! the two rewrites nothing.
use std::str::FromStr;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use uuid::Uuid;

use super::store::{self, Origin};
use crate::error::{HubError, Result};
use crate::report_gate::{Report, Salience};
use crate::storage::WriteTx;
use crate::supervisor::transcript::{self, Role};
use crate::supervisor::ChannelProvider;

/// A resolved delivery target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The app transcript (always the owner's).
    App,
    /// A chat session (its storage key), with the owner message the delivery answers.
    Session {
        key: String,
        origin_message_id: Option<String>,
    },
}

/// The conversation `origin` came from. An app-side adapter, or a chat turn whose binding is
/// gone, goes to the app transcript.
pub async fn target_of(pool: &SqlitePool, origin: &Origin) -> Result<Target> {
    let provider = ChannelProvider::from_str(&origin.adapter).unwrap_or(ChannelProvider::DESKTOP);
    if !provider.is_messenger() {
        return Ok(Target::App);
    }
    let Some(binding_id) = origin.binding_id.as_deref() else {
        return Ok(Target::App);
    };
    let binding: Option<(String, String, String)> = sqlx::query_as(
        "SELECT provider, channel_id, thread_id FROM supervisor_channel_bindings WHERE binding_id = ?",
    )
    .bind(binding_id)
    .fetch_optional(pool)
    .await?;
    let Some((bound, channel_id, thread_id)) = binding else {
        return Ok(Target::App);
    };
    let bound = ChannelProvider::from_str(&bound).unwrap_or(provider);
    let session = crate::supervisor::goal_report::session_of(
        bound,
        &channel_id,
        &thread_id,
        &origin.principal,
    );
    Ok(Target::Session {
        key: session.storage_key(),
        origin_message_id: Some(origin.message_id.clone()),
    })
}

/// One message to deliver once.
#[derive(Debug, Clone)]
pub struct Delivery<'a> {
    /// The occurrence this delivery is: job id and due stamp.
    pub job_id: &'a str,
    pub due_at: &'a str,
    /// The outcome recorded with the claim (`delivered`, `skipped_late`, `admitted`, ...).
    pub outcome: &'a str,
    pub note: Option<&'a str>,
    pub text: &'a str,
}

/// The transcript request id and chat topic of an occurrence.
pub fn delivery_key(job_id: &str, due_at: &str) -> String {
    format!("secretary:{job_id}:{due_at}")
}

/// Delivers `delivery` to `target` once. Returns false when its occurrence was claimed before
/// (nothing is written again).
pub async fn deliver(
    pool: &SqlitePool,
    target: &Target,
    delivery: &Delivery<'_>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let key = delivery_key(delivery.job_id, delivery.due_at);
    match target {
        Target::App => {
            if store::occurrence_done(pool, delivery.job_id, delivery.due_at).await? {
                return Ok(false);
            }
            transcript::append(
                pool,
                Role::Supervisor,
                delivery.text,
                &[],
                &key,
                now.timestamp_millis(),
            )
            .await
            .map_err(|error| HubError::message(error.to_string()))?;
            store::claim(
                pool,
                delivery.job_id,
                delivery.due_at,
                delivery.outcome,
                delivery.note,
                now,
            )
            .await
        }
        Target::Session {
            key: session,
            origin_message_id,
        } => {
            let mut report = Report::new(
                Uuid::new_v4().to_string(),
                "secretary",
                &key,
                Salience::Action,
                delivery.text,
            );
            if let Some(origin) = origin_message_id {
                report = report.with_origin(origin);
            }
            // The owner asked for this: it is a reply to him, never unsolicited narration.
            report.reply_to_owner = true;
            let mut tx = pool.begin_write().await?;
            if !store::claim_in(
                &mut tx,
                delivery.job_id,
                delivery.due_at,
                delivery.outcome,
                delivery.note,
                now,
            )
            .await?
            {
                return Ok(false);
            }
            let (_, outbox_id) = crate::report_gate::queue_delivery_in(
                &mut tx,
                session,
                &report,
                false,
                delivery.text,
                None,
            )
            .await?;
            tx.commit().await?;
            if let Some(outbox_id) = outbox_id {
                crate::owner_alert::post_queued(pool, outbox_id, session, delivery.text).await?;
            }
            Ok(true)
        }
    }
}

/// Records occurrence `due_at` of `job_id` with nothing delivered (a skipped brief).
pub async fn record_only(
    pool: &SqlitePool,
    job_id: &str,
    due_at: &str,
    outcome: &str,
    note: Option<&str>,
    now: DateTime<Utc>,
) -> Result<bool> {
    store::claim(pool, job_id, due_at, outcome, note, now).await
}
