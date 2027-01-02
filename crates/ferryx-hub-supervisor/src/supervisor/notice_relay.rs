//! Hands the stored owner notices (`work_outbox`) to the conversation each goal came from. A
//! notice is marked accepted in the same transaction that stores its message, so a crash between
//! any two statements neither loses it nor tells it twice. One that cannot be handed over stays
//! for a later try.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use ferryx_hub_work::limits::SETUP_MISSING_MAX_RETRIES;
use ferryx_hub_work::store::{self, Acceptance, DueNotice, Subject};
use ferryx_hub_work::{BlockKind, NoticeKind};
use sqlx::SqlitePool;
use uuid::Uuid;

use super::goal_report::{origin_of, session_of, Origin};
use super::notice_text;
use super::runtime::ReportNotice;
use super::transcript::{self, Role};
use super::{RunState, SupervisorError, SupervisorRuntime};
use crate::chat::session::SessionKey;
use crate::report_gate::{Decision, Report, Salience};
use crate::storage::WriteTx;

const ERROR_RETRY_DELAY: Duration = Duration::from_secs(60);

/// Where one message goes.
enum Destination {
    /// The app transcript; `phone` also raises a push.
    App { phone: bool },
    /// The chat conversation of the request, as a reply to it.
    Chat {
        session: SessionKey,
        source_message_id: String,
    },
}

/// One message to the owner, about one goal or, after the cut-over, several.
struct Message {
    goal_id: String,
    title: String,
    body: String,
    state: RunState,
    salience: Salience,
}

/// Runs the relay for one hub generation: a pass at the start, on every goal change and when
/// the next item falls due.
pub async fn run(pool: SqlitePool, rt: Arc<SupervisorRuntime>) {
    let mut changes = rt.changes().subscribe();
    loop {
        let wait = match pass(&pool, &rt).await {
            Ok(wait) => wait,
            Err(error) => {
                tracing::warn!(%error, "notice relay pass failed");
                Some(ERROR_RETRY_DELAY)
            }
        };
        let due = async {
            match wait {
                Some(wait) => tokio::time::sleep(wait).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            // A lagged receiver needs the same pass; `rt` keeps the channel open.
            _ = changes.recv() => {}
            () = due => {}
        }
    }
}

/// One delivery, then how long until something falls due.
async fn pass(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
) -> Result<Option<Duration>, SupervisorError> {
    // Nothing announces a takeover, so a standby looks again by the clock.
    if !crate::holder::is_holder_now() {
        return Ok(Some(ERROR_RETRY_DELAY));
    }
    let now_ms = chrono::Utc::now().timestamp_millis();
    deliver_due(pool, rt, now_ms).await?;
    let mut conn = pool.acquire().await?;
    let next = store::next_due(&mut conn, now_ms).await?;
    Ok(next.map(|at| Duration::from_millis(u64::try_from(at.saturating_sub(now_ms)).unwrap_or(0))))
}

/// Hands over every notice due at `now_ms` and returns how many were accepted. Nothing is done
/// while this hub is not the holder.
///
/// # Errors
/// Storage errors while listing the notices or recording a failed one.
pub async fn deliver_due(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    now_ms: i64,
) -> Result<usize, SupervisorError> {
    if !crate::holder::is_holder_now() {
        return Ok(0);
    }
    let notices = {
        let mut conn = pool.acquire().await?;
        store::due_notices(&mut conn, now_ms).await?
    };
    let mut accepted = 0;
    let mut unrecorded = None;
    // The goals the cut-over stopped, by conversation (`None` is the app transcript).
    let mut upgrades: BTreeMap<Option<String>, Vec<(&DueNotice, Destination, String)>> =
        BTreeMap::new();
    for notice in &notices {
        let outcome = match &notice.subject {
            Subject::Work(kind) => deliver_one(pool, rt, notice, Some(kind), now_ms).await,
            Subject::Line => deliver_one(pool, rt, notice, None, now_ms).await,
            Subject::StoppedAtUpgrade => match upgrade_entry(pool, notice).await {
                Ok((destination, line)) => {
                    let conversation = match &destination {
                        Destination::App { .. } => None,
                        Destination::Chat { session, .. } => Some(session.storage_key()),
                    };
                    let group = upgrades.entry(conversation).or_default();
                    // A phone request leads its group, so the one message is pushed.
                    if matches!(destination, Destination::App { phone: true }) {
                        group.insert(0, (notice, destination, line));
                    } else {
                        group.push((notice, destination, line));
                    }
                    Ok(0)
                }
                Err(error) => Err(error),
            },
        };
        match outcome {
            Ok(count) => accepted += count,
            Err(error) => {
                if let Err(unsaved) = record_failure(pool, notice, &error, now_ms).await {
                    unrecorded.get_or_insert(unsaved);
                }
            }
        }
    }
    for group in upgrades.into_values() {
        let notices: Vec<&DueNotice> = group.iter().map(|(notice, ..)| *notice).collect();
        match deliver_upgrade(pool, rt, &group, &notices, now_ms).await {
            Ok(count) => accepted += count,
            Err(error) => {
                for notice in notices {
                    if let Err(unsaved) = record_failure(pool, notice, &error, now_ms).await {
                        unrecorded.get_or_insert(unsaved);
                    }
                }
            }
        }
    }
    match unrecorded {
        Some(error) => Err(error),
        None => Ok(accepted),
    }
}

async fn record_failure(
    pool: &SqlitePool,
    notice: &DueNotice,
    error: &SupervisorError,
    now_ms: i64,
) -> Result<(), SupervisorError> {
    tracing::warn!(key = %notice.key, %error, "an owner notice was not handed over");
    let mut conn = pool.acquire().await?;
    store::notice_failed(&mut conn, notice, &error.to_string(), now_ms).await?;
    Ok(())
}

/// Why a notice is accepted without a message of its own, if someone else tells it.
async fn spoken_by_other(
    pool: &SqlitePool,
    notice: &DueNotice,
    kind: &NoticeKind,
) -> Result<Option<Acceptance>, SupervisorError> {
    let goal_id = notice.goal_id.as_str();
    Ok(match kind {
        NoticeKind::Done | NoticeKind::Cancelled
            if super::plan_parts::parent_of(pool, goal_id).await?.is_some() =>
        {
            Some(Acceptance::SpokenByParent)
        }
        NoticeKind::Block(BlockKind::RunFailed) | NoticeKind::Reminder(BlockKind::RunFailed)
            if super::backlog::waits_on(pool, goal_id).await? =>
        {
            Some(Acceptance::SpokenByBacklog)
        }
        NoticeKind::Block(BlockKind::OwnerDecision)
        | NoticeKind::Reminder(BlockKind::OwnerDecision)
            if parent_asks_the_same(pool, notice).await? =>
        {
            Some(Acceptance::SpokenByParent)
        }
        NoticeKind::Block(BlockKind::SetupMissing)
            if (1..SETUP_MISSING_MAX_RETRIES)
                .contains(&super::work_apply::load(pool, goal_id).await?.setup_retries) =>
        {
            Some(Acceptance::SpokenByRetry)
        }
        _ => None,
    })
}

/// Whether the notice is about a plan part's hold that its parent holds too: approving the
/// parent releases both, so the parent's request speaks for the part.
async fn parent_asks_the_same(
    pool: &SqlitePool,
    notice: &DueNotice,
) -> Result<bool, SupervisorError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(
           SELECT 1 FROM work_blocks part
             JOIN supervisor_goal_parts p ON p.child_goal_id = part.goal_id
             JOIN work_blocks whole ON whole.goal_id = p.parent_goal_id
              AND whole.kind = part.kind AND whole.ref IS part.ref AND whole.closed_at_ms IS NULL
            WHERE part.goal_id = ?1 AND part.kind = 'owner_decision' AND part.closed_at_ms IS NULL
              AND (part.notice_key = ?2 OR ?2 LIKE '%:' || part.block_id || ':reminder'))",
    )
    .bind(&notice.goal_id)
    .bind(&notice.key)
    .fetch_one(pool)
    .await?)
}

async fn deliver_one(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    notice: &DueNotice,
    kind: Option<&NoticeKind>,
    now_ms: i64,
) -> Result<usize, SupervisorError> {
    let other = match kind {
        Some(kind) => spoken_by_other(pool, notice, kind).await?,
        None => None,
    };
    let text = match other {
        Some(acceptance) => Err(acceptance),
        None => notice_text::build(pool, notice)
            .await?
            .ok_or(Acceptance::Settled),
    };
    let text = match text {
        Ok(text) => text,
        Err(acceptance) => {
            let mut conn = pool.acquire().await?;
            let accepted = store::accept_in(&mut conn, &notice.key, acceptance, now_ms).await?;
            return Ok(usize::from(accepted));
        }
    };
    let destination = destination_of(pool, &notice.goal_id).await?;
    let message = Message {
        goal_id: notice.goal_id.clone(),
        title: text.title,
        body: text.body,
        state: text.state,
        salience: text.salience,
    };
    hand_over(pool, rt, &destination, message, &[notice], now_ms).await
}

async fn destination_of(pool: &SqlitePool, goal_id: &str) -> Result<Destination, SupervisorError> {
    let (provider, channel_id, thread_id, source_message_id) =
        match origin_of(pool, goal_id).await? {
            Origin::App { phone } => return Ok(Destination::App { phone }),
            Origin::Chat {
                provider,
                channel_id,
                thread_id,
                source_message_id,
            } => (provider, channel_id, thread_id, source_message_id),
        };
    let goal = super::goal_of(pool, goal_id)
        .await?
        .ok_or_else(|| SupervisorError::NotFound {
            kind: "goal",
            id: goal_id.to_owned(),
        })?;
    Ok(Destination::Chat {
        session: session_of(provider, &channel_id, &thread_id, &goal.owner_principal),
        source_message_id,
    })
}

async fn upgrade_entry(
    pool: &SqlitePool,
    notice: &DueNotice,
) -> Result<(Destination, String), SupervisorError> {
    let destination = destination_of(pool, &notice.goal_id).await?;
    let line = notice_text::upgrade_line(pool, notice).await?;
    Ok((destination, line))
}

/// One message for all the goals of one conversation that the cut-over stopped.
async fn deliver_upgrade(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    group: &[(&DueNotice, Destination, String)],
    notices: &[&DueNotice],
    now_ms: i64,
) -> Result<usize, SupervisorError> {
    let Some((first, destination, _)) = group.first() else {
        return Ok(0);
    };
    let count = group.len();
    let title = crate::locale::text(
        &format!("업데이트하면서 작업 {count}건이 멈췄어요"),
        &format!("The update stopped {count} goal(s)"),
    );
    let lines: String = group
        .iter()
        .map(|(_, _, line)| format!("\n{line}"))
        .collect();
    let message = Message {
        goal_id: first.goal_id.clone(),
        body: format!("{title}{lines}"),
        title,
        state: RunState::AwaitingOwner,
        salience: Salience::Action,
    };
    hand_over(pool, rt, destination, message, notices, now_ms).await
}

/// Stores `message` and accepts `notices` in one transaction, keyed by the first notice. Writes
/// nothing when one of them was accepted meanwhile.
async fn hand_over(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    destination: &Destination,
    message: Message,
    notices: &[&DueNotice],
    now_ms: i64,
) -> Result<usize, SupervisorError> {
    let Some(first) = notices.first() else {
        return Ok(0);
    };
    let mut tx = pool.begin_write().await?;
    let mut acceptance = Acceptance::Told;
    let mut queued = None;
    match destination {
        Destination::App { .. } => {
            transcript::insert(
                &mut tx,
                Role::Supervisor,
                &message.body,
                &[],
                &first.key,
                transcript::now_ms(),
            )
            .await
            .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
        }
        Destination::Chat {
            session,
            source_message_id,
        } => {
            let mut report = Report::new(
                Uuid::new_v4().to_string(),
                "supervisor-goal",
                &first.key,
                message.salience,
                &message.body,
            )
            .with_state(&first.key)
            .with_origin(source_message_id);
            // It answers the request the owner made; the gate must not read it as narration.
            report.reply_to_owner = true;
            let (decision, outbox_id) = crate::report_gate::queue_delivery_in(
                &mut tx,
                &session.storage_key(),
                &report,
                false,
                &message.body,
                None,
            )
            .await
            .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
            match decision {
                // The topic is the notice key, so a duplicate is this same notice.
                Decision::Sent | Decision::Digest | Decision::Duplicate => {}
                Decision::Muted => acceptance = Acceptance::Muted,
                Decision::Internal | Decision::Empty | Decision::Stale => {
                    return Err(SupervisorError::Invalid(format!(
                        "the report gate answered {}",
                        decision.as_str()
                    )));
                }
            }
            queued = outbox_id.map(|id| (id, session.storage_key()));
        }
    }
    for notice in notices {
        if !store::accept_in(&mut tx, &notice.key, acceptance, now_ms).await? {
            return Ok(0);
        }
    }
    tx.commit().await?;
    if matches!(destination, Destination::App { phone: true }) {
        rt.reports().announce(ReportNotice {
            goal_id: message.goal_id,
            state: message.state,
            title: message.title,
        });
    }
    if let Some((outbox_id, session)) = queued {
        // The message is stored and accepted; the outbox retry sends what this post does not.
        if let Err(error) =
            crate::owner_alert::post_queued(pool, outbox_id, &session, &message.body).await
        {
            tracing::warn!(%error, outbox_id, "an owner notice was queued but not reconciled");
        }
    }
    Ok(notices.len())
}
