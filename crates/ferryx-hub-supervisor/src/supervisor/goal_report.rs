//! The words of a goal's owner messages, where its conversation is, and the lines posted outside
//! the notice relay.
//!
//! [`settled_body`] is the five-part report of a done goal: outcome, what changed, checks
//! run, checks not run, next step. The notice relay delivers it; [`origin_of`] says where.
//! [`report_line`] posts one other line into the goal's conversation, and
//! [`reconcile_uncertain`] finds the posts of either whose receipt was lost.
//!
//! Every report line that looks like a credential ([`looks_like_secret`]) is dropped: a settle
//! detail can quote a log line, and a credential never reaches the owner's chat.
pub use super::runtime::{ReportNotice, ReportNotices};
use std::str::FromStr;

use ferryx_hub_work::{DispatchState, Phase, Work};
use sqlx::SqlitePool;
use uuid::Uuid;

use super::delivery_report;
use super::goal_delivery::{self, DeliveryRecord};
use super::memory_import::looks_like_secret;
use super::transcript::{self, Role};
use super::{ChannelProvider, RunState, SupervisorError};
use crate::report_gate::{Report, Salience};
use crate::storage::now_rfc3339;

/// The requirements of the goal's lane split into the checks that ran and those that did not.
async fn checks_of(
    pool: &SqlitePool,
    lane_key: &str,
) -> Result<(Vec<String>, Vec<String>), SupervisorError> {
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT req_id, text, verifier, status FROM lane_goal_requirements
         WHERE lane_key = ? ORDER BY rowid",
    )
    .bind(lane_key)
    .fetch_all(pool)
    .await?;
    let mut run = Vec::new();
    let mut not_run = Vec::new();
    for (id, text, verifier, status) in rows {
        let line = crate::locale::text(
            &text,
            &format!("{id} {status}: {text} (verifier: {verifier})"),
        );
        if status == "pending" {
            not_run.push(line);
        } else {
            run.push(line);
        }
    }
    Ok((run, not_run))
}

fn list_or_none(lines: &[String]) -> String {
    if lines.is_empty() {
        crate::locale::text("없음", "none")
    } else {
        lines.join("; ")
    }
}

/// The proof of a checked goal is for the task's record, not for the owner.
fn verified_words() -> String {
    crate::locale::text(
        "Ferryx가 모든 요구사항을 직접 확인했습니다.",
        "Ferryx checked every requirement itself.",
    )
}

/// Whether `word` is a typed code such as `DISPATCH_FAILED`.
fn is_code(word: &str) -> bool {
    word.contains('_')
        && word
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// A recorded reason as the owner reads it outside a report: the message without the typed codes
/// in front of it or of its `; ` joined parts. A reason that is only a code reads as that code's
/// words.
pub(crate) fn plain_reason(reason: &str) -> String {
    let reason = reason.trim();
    let parts: Vec<&str> = reason
        .split("; ")
        .map(|mut part| {
            while let Some((code, rest)) = part.split_once(':') {
                if !is_code(code.trim()) {
                    break;
                }
                part = rest.trim_start();
            }
            part
        })
        .filter(|part| !part.is_empty() && !is_code(part))
        .collect();
    if !parts.is_empty() {
        return parts.join("; ");
    }
    let words = reason
        .trim_end_matches(':')
        .to_ascii_lowercase()
        .replace('_', " ");
    crate::locale::text(
        &format!("자세한 내용이 기록되지 않았습니다 ({words})"),
        &format!("no further detail was recorded ({words})"),
    )
}

/// Everything the five-part body is made of.
struct Facts<'a> {
    title: &'a str,
    detail: Option<&'a str>,
    /// The goal is done and records the evidence it was done on.
    verified: bool,
    change: Option<String>,
    run: Vec<String>,
    not_run: Vec<String>,
    /// What finished and what did not, for a split goal.
    parts: Option<String>,
    /// The delivery, when the goal needs one.
    delivery: Option<DeliveryRecord>,
}

/// The report body: outcome headline, then the five parts, without any line that looks like a
/// credential.
fn body_of(facts: &Facts<'_>) -> String {
    let word = crate::locale::text("완료", "completed");
    let next = match &facts.delivery {
        Some(delivery) if delivery.state.is_open() => crate::locale::text(
            "아래 전달 상태를 확인해 주세요.",
            "See the delivery line below.",
        ),
        _ => crate::locale::text(
            "결과를 확인해 주세요. 남은 일은 없습니다.",
            "Review the result; nothing else is pending.",
        ),
    };
    let detail = facts
        .detail
        .map(str::trim)
        .filter(|detail| !detail.is_empty());
    let detail = match detail {
        _ if facts.verified => verified_words(),
        Some(detail) => detail.to_owned(),
        None => crate::locale::text("기록된 내용이 없습니다", "no detail was recorded"),
    };
    let change = facts.change.clone().unwrap_or_else(|| {
        crate::locale::text(
            "커밋된 변경이 없습니다",
            "Ferryx recorded no change for this goal",
        )
    });
    let (run, not_run) = (list_or_none(&facts.run), list_or_none(&facts.not_run));
    let title = facts.title;
    let text = crate::locale::text(
        &format!("{word}: {title}\n결과: {detail}\n바뀐 것: {change}\n확인한 것: {run}\n확인하지 못한 것: {not_run}\n다음: {next}"),
        &format!("{word}: {title}\nOutcome: {detail}\nWhat changed: {change}\nChecks run: {run}\nChecks not run: {not_run}\nNext step: {next}"),
    );
    let text = match &facts.parts {
        Some(parts) => format!("{text}\n{parts}"),
        None => text,
    };
    let text = match &facts.delivery {
        Some(delivery) => {
            let status = delivery_report::status_line(delivery);
            let line =
                crate::locale::text(&format!("전달: {status}"), &format!("Delivery: {status}"));
            format!("{text}\n{line}")
        }
        None => text,
    };
    text.lines()
        .filter(|line| !looks_like_secret(line))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

/// The conversation lane of a bound chat origin. The sender component is the owner's provider
/// id (the last component of the principal), so the report lands in the same lane as the
/// inbound message it answers.
pub fn session_of(
    provider: ChannelProvider,
    channel_id: &str,
    thread_id: &str,
    owner_principal: &str,
) -> crate::chat::session::SessionKey {
    use crate::chat::session::SessionKey;
    let thread = (!thread_id.is_empty()).then(|| thread_id.to_owned());
    let owner_id = owner_principal
        .rsplit(':')
        .next()
        .unwrap_or(owner_principal);
    match crate::chat::adapter::adapter_for(provider.as_str()) {
        Some(adapter) => adapter.bound_session(channel_id, thread, owner_id),
        None => SessionKey::new(
            provider.as_str(),
            None::<String>,
            channel_id,
            thread,
            owner_id,
        ),
    }
}

/// Where a goal's reports go: the conversation its request came from, or the app transcript.
pub(super) enum Origin {
    /// The app transcript; `phone` when the request came from the phone (its report is pushed).
    App { phone: bool },
    /// The chat channel and thread of a bound Slack, Discord or Telegram request.
    Chat {
        provider: ChannelProvider,
        channel_id: String,
        thread_id: String,
        source_message_id: String,
    },
}

/// The origin of the request that admitted `goal_id`. A goal with no request, or a chat request
/// whose binding is gone, reports in the app transcript, which is always the owner's.
pub(super) async fn origin_of(pool: &SqlitePool, goal_id: &str) -> Result<Origin, SupervisorError> {
    // A part answers where the owner gave the whole command.
    let parent = super::plan_parts::parent_of(pool, goal_id).await?;
    let goal_id = parent.as_deref().unwrap_or(goal_id);
    let origin: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT source_adapter, source_message_id, channel_binding_id
         FROM supervisor_requests WHERE goal_id = ? ORDER BY id LIMIT 1",
    )
    .bind(goal_id)
    .fetch_optional(pool)
    .await?;
    let Some((adapter, source_message_id, binding)) = origin else {
        return Ok(Origin::App { phone: false });
    };
    let binding = match binding {
        None => None,
        Some(binding_id) => {
            sqlx::query_as::<_, (String, String, String)>(
                "SELECT provider, channel_id, thread_id FROM supervisor_channel_bindings
             WHERE binding_id = ?",
            )
            .bind(&binding_id)
            .fetch_optional(pool)
            .await?
        }
    };
    let provider = ChannelProvider::from_str(&adapter)?;
    let chat_origin = binding.filter(|_| provider.is_messenger());
    let Some((provider_text, channel_id, thread_id)) = chat_origin else {
        return Ok(Origin::App {
            phone: provider == ChannelProvider::PHONE,
        });
    };
    Ok(Origin::Chat {
        provider: ChannelProvider::from_str(&provider_text)?,
        channel_id,
        thread_id,
        source_message_id,
    })
}

/// The key of the line announcing automatic retry `attempt` of `goal_id`: its transcript request
/// id and its chat topic, so the line is written once per attempt.
pub fn retry_key(goal_id: &str, attempt: u32) -> String {
    format!("goal-retry:{goal_id}:a{attempt}")
}

/// Tells the conversation `goal_id` came from that automatic retry `attempt` started, once per
/// attempt: queued into the same chat thread through the owner alert outbox, or written to the
/// app transcript. Returns whether something new was written.
pub async fn report_retry(
    pool: &SqlitePool,
    goal_id: &str,
    attempt: u32,
) -> Result<bool, SupervisorError> {
    // A part's retries are progress, not something the owner asked to hear about.
    if super::plan_parts::parent_of(pool, goal_id).await?.is_some() {
        return Ok(false);
    }
    let key = retry_key(goal_id, attempt);
    let body = format!(
        "Retrying after a setup error (attempt {attempt} of {})",
        super::AUTO_RETRY_LIMIT
    );
    report_line(pool, goal_id, &key, &body).await
}

/// Tells the conversation `goal_id` came from one line, `body`, once per `key`: queued into the
/// same chat thread through the owner alert outbox, or written to the app transcript. Returns
/// whether something new was written.
pub async fn report_line(
    pool: &SqlitePool,
    goal_id: &str,
    key: &str,
    body: &str,
) -> Result<bool, SupervisorError> {
    let (key, body) = (key.to_owned(), body.to_owned());
    let origin = origin_of(pool, goal_id).await?;
    let (provider, channel_id, thread_id, source_message_id) = match origin {
        Origin::App { .. } => {
            let (_, created) = transcript::append(
                pool,
                Role::Supervisor,
                &body,
                &[],
                &key,
                transcript::now_ms(),
            )
            .await
            .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
            return Ok(created);
        }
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
    let session = session_of(provider, &channel_id, &thread_id, &goal.owner_principal);
    let mut report = Report::new(
        Uuid::new_v4().to_string(),
        "supervisor-goal",
        &key,
        Salience::Result,
        &body,
    )
    .with_state(&key)
    .with_origin(&source_message_id);
    report.reply_to_owner = true;
    let (_, outbox_id) = crate::report_gate::queue_delivery(
        pool,
        &session.storage_key(),
        &report,
        false,
        &body,
        None,
    )
    .await
    .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
    let Some(outbox_id) = outbox_id else {
        return Ok(false);
    };
    crate::owner_alert::post_queued(pool, outbox_id, &session.storage_key(), &body)
        .await
        .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
    Ok(true)
}

/// Why a goal in `delivery_uncertain` waits and how the owner ends it.
pub(crate) fn uncertain_words(goal_id: &str) -> String {
    crate::locale::text(
        &format!("작업자가 시작했는지 확인되지 않아 다시 보내지 않았습니다. 첫 작업자가 아직 실행 중일 수 있으니 먼저 확인해 주세요. 그다음 다시 보내려면 '작업 다시 보내기 {goal_id}', 그만두려면 '작업 취소 {goal_id}'라고만 보내 주세요."),
        &format!("It was not confirmed that a worker started, so nothing was sent again. The first worker may still be running, so check that first. Then send just 'resend goal {goal_id}' to send it again, or 'cancel goal {goal_id}' to give it up."),
    )
}

/// The same for a worker that did start, and whose end the hub could not read.
fn unread_end_words(goal_id: &str) -> String {
    crate::locale::text(
        &format!("작업자가 시작했지만 어떻게 끝났는지 확인하지 못했습니다. 일부를 이미 했거나 아직 실행 중일 수 있으니 먼저 확인해 주세요. 그다음 다시 보내려면 '작업 다시 보내기 {goal_id}', 그만두려면 '작업 취소 {goal_id}'라고만 보내 주세요."),
        &format!("The worker started, but how it ended could not be read. It may have done part of the work or may still be running, so check that first. Then send just 'resend goal {goal_id}' to send it again, or 'cancel goal {goal_id}' to give it up."),
    )
}

/// Why `work` waits in `delivery_uncertain`, in the words for what it waits on, and whether they
/// name the reason by themselves.
pub(super) fn uncertain_reason(goal_id: &str, work: &Work) -> (String, bool) {
    if let Some(words) = unconfirmed_correction(goal_id, work) {
        (words, true)
    } else if work.phase == Phase::Running {
        (unread_end_words(goal_id), false)
    } else {
        (uncertain_words(goal_id), false)
    }
}

/// [`unconfirmed_correction_words`] when what `work` waits for is a correction typed into a live
/// run: only such a send has texts before it.
fn unconfirmed_correction(goal_id: &str, work: &Work) -> Option<String> {
    let steered = work.attempt().is_some_and(|attempt| {
        attempt.state == DispatchState::Uncertain && !attempt.earlier.is_empty()
    });
    let running = work.phase == Phase::Running && work.run.is_some();
    (steered && (running || work.phase == Phase::Checking))
        .then(|| unconfirmed_correction_words(goal_id, running))
}

/// The same for a correction typed into a run that was working. `running` says it still is.
pub(super) fn unconfirmed_correction_words(goal_id: &str, running: bool) -> String {
    let (korean, english) = if running {
        (
            "작업자는 계속 실행 중입니다.",
            "The worker is still running.",
        )
    } else {
        (
            "작업자는 끝났고, 결과는 답을 받은 뒤 확인합니다.",
            "The worker has finished; its result is checked after your answer.",
        )
    };
    crate::locale::text(
        &format!("고친 내용이 작업자에게 전달됐는지 확인되지 않아 다시 입력하지 않았습니다. {korean} 전달됐으면 Ferryx 앱에서 '전달됨'으로 표시해 주세요. 다시 보내려면 '작업 다시 보내기 {goal_id}'(작업자를 멈추고 지시와 고친 내용을 함께 보냅니다), 그만두려면 '작업 취소 {goal_id}'라고만 보내 주세요."),
        &format!("It was not confirmed that your correction reached the worker, so it was not typed again. {english} If it arrived, mark it delivered in the Ferryx app. Otherwise send just 'resend goal {goal_id}' to stop the worker and send the instruction with the correction, or 'cancel goal {goal_id}' to give the task up."),
    )
}

/// The five-part report of `goal_id` as it stands, without any line that looks like a
/// credential; `None` when the goal is not done or there is nothing to say.
pub(super) async fn settled_body(
    pool: &SqlitePool,
    goal_id: &str,
) -> Result<Option<String>, SupervisorError> {
    // One read of the lane and its goal: the report names the lane's own title.
    let view = crate::lanes::view_by_goal(pool, goal_id)
        .await
        .map_err(|error| SupervisorError::Storage(error.to_string()))?
        .ok_or_else(|| SupervisorError::NotFound {
            kind: "goal",
            id: goal_id.to_owned(),
        })?;
    let Some(goal) = view.supervisor_goal.clone() else {
        return Err(SupervisorError::NotFound {
            kind: "goal",
            id: goal_id.to_owned(),
        });
    };
    if goal.run_state != RunState::Completed {
        return Ok(None);
    }
    let pr: Option<(String, String)> =
        sqlx::query_as("SELECT url, state FROM lane_pull_requests WHERE lane_key = ?")
            .bind(&goal.lane_key)
            .fetch_optional(pool)
            .await?;
    let (run, mut not_run) = checks_of(pool, &goal.lane_key).await?;
    let files = super::parts_finish::committed_files(pool, goal_id).await?;
    let change: Vec<String> = pr
        .map(|(url, state)| format!("pull request {url} ({state})"))
        .into_iter()
        .chain(files.map(|files| files.join(", ")))
        .collect();
    let change = (!change.is_empty()).then(|| change.join("; "));
    if super::plan_parts::parent_of(pool, goal_id).await?.is_none() {
        let reviewed: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM supervisor_goal_runs
              WHERE goal_id = ? AND state = 'succeeded' AND instr(run_id, 'review:') = 1)",
        )
        .bind(goal_id)
        .fetch_one(pool)
        .await?;
        if !reviewed {
            if super::parts_finish::parent_tree(pool, &goal.lane_key)
                .await?
                .is_some()
            {
                match super::parts_finish::uncommitted_files(pool, &goal.lane_key).await {
                    Ok(dirty) if !dirty.is_empty() => {
                        not_run.push(crate::locale::text(
                            "리뷰하지 않음 (자체 워크트리에 커밋 없음; 커밋되지 않은 변경)",
                            "not reviewed (its own worktree has no commit; \
                             changes left uncommitted)",
                        ));
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            %goal_id,
                            "the worktree status could not be read for the report"
                        );
                    }
                }
            } else if change.is_some()
                || super::admission::goal_grant(pool, goal_id)
                    .await?
                    .iter()
                    .any(|operation| {
                        matches!(
                            operation,
                            super::admission::OperationClass::Edit
                                | super::admission::OperationClass::Commit
                        )
                    })
            {
                // A goal without write access changed nothing; any other may have.
                not_run.push(crate::locale::text(
                    "리뷰하지 않음 (이 컴퓨터에 자체 로컬 워크트리가 없어 변경을 확인할 수 없음)",
                    "not reviewed (it has no worktree of its own on this computer, so its \
                     changes cannot be checked here)",
                ));
            }
        }
    }
    let delivery = goal_delivery::get_delivery(pool, goal_id)
        .await
        .map_err(|error| SupervisorError::Storage(error.to_string()))?;
    let verified: bool = sqlx::query_scalar(
        "SELECT phase = 'done' AND evidence_id IS NOT NULL AND evidence_revision IS NOT NULL
           FROM supervisor_goals WHERE goal_id = ?",
    )
    .bind(goal_id)
    .fetch_one(pool)
    .await?;
    let body = body_of(&Facts {
        verified,
        title: &view.title,
        detail: goal.state_detail.as_deref(),
        change,
        run,
        not_run,
        parts: super::parts_finish::parts_summary(pool, goal_id).await?,
        delivery,
    });
    Ok((!body.is_empty()).then_some(body))
}

/// Settles the goal posts that may have reached the messenger without a recorded receipt (the
/// outbox row is uncertain, or its sender died mid-post) by reading the thread: when the post's
/// headline is in it, the receipt is recorded and the row is delivered. A post not found is
/// left uncertain; it is never posted again. Returns how many posts were found.
pub async fn reconcile_uncertain(pool: &SqlitePool) -> Result<usize, SupervisorError> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT o.id, o.session_key, o.text FROM chat_outbox o
          WHERE o.delivered_at IS NULL AND o.cancelled_at IS NULL
            AND (o.send_uncertain_at IS NOT NULL
                 OR (o.send_inflight IS NOT NULL
                     AND julianday(o.send_claim_until) <= julianday(?)))
            AND EXISTS(SELECT 1 FROM report_delivery_parts p
                  WHERE p.outbox_id = o.id
                    AND json_extract(p.report_json, '$.source') = 'supervisor-goal')
          ORDER BY o.id",
    )
    .bind(now_rfc3339())
    .fetch_all(pool)
    .await?;
    let mut found = 0;
    for (outbox_id, session_key, text) in rows {
        let Ok(session) = crate::chat::session::SessionKey::from_storage_key(&session_key) else {
            continue;
        };
        let (channel, Some(thread)) = (session.channel_id, session.thread_id) else {
            continue;
        };
        let Some(adapter) = crate::chat::adapter::adapter_for(&session.platform) else {
            continue;
        };
        let headline = text.lines().next().unwrap_or_default().trim().to_owned();
        let messages = match adapter.thread_messages(&channel, &thread).await {
            Ok(messages) => messages,
            Err(error) => {
                tracing::warn!(outbox_id, %error, "the thread of an uncertain goal post was not read");
                continue;
            }
        };
        let Some((ts, _)) = messages.into_iter().find(|(_, message)| {
            !headline.is_empty() && message.replace('*', "").contains(&headline)
        }) else {
            continue;
        };
        sqlx::query(
            "UPDATE chat_outbox SET delivered_at = ?,
                    send_uncertain_at = COALESCE(send_uncertain_at,
                        strftime('%Y-%m-%dT%H:%M:%fZ', send_claim_until, ?)),
                    posted_channel = ?, posted_ts = ?,
                    send_claim = NULL, send_claim_until = NULL, send_inflight = NULL
              WHERE id = ? AND delivered_at IS NULL",
        )
        .bind(now_rfc3339())
        .bind(crate::chat::reply::before_lease())
        .bind(&channel)
        .bind(&ts)
        .bind(outbox_id)
        .execute(pool)
        .await?;
        found += 1;
    }
    Ok(found)
}
