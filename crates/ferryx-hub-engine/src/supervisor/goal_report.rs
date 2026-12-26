//! One five-part report per settled goal, posted in the conversation the goal came from (todo 13).
//!
//! A goal that settles asks the owner something: it completed the work, it failed, or it needs
//! an answer only the owner can give. Whichever it is, the answer belongs where the request was
//! made, so [`report_settled`] reads the goal's run state and the origin of the request that
//! admitted it (adapter, channel binding, source message: recorded at admission in
//! `supervisor_requests`) and writes one report:
//!
//! - `desktop`, `phone`, `cli` and `mcp` origins (and a chat origin whose binding is gone) get
//!   the report in the app transcript, keyed [`report_key`] so a replay writes nothing. A
//!   `phone` origin also raises a [`ReportNotice`]; the daemon turns it into a push through
//!   [`super::push_policy::report_push`].
//! - `slack` and `discord` origins with a channel binding get the report queued into the same
//!   channel and thread (`report_gate::queue_delivery_in`) and posted through the owner alert
//!   outbox. The queue and its `supervisor_goal_reports` row commit together, so a restart never
//!   queues it twice. A crash between Slack accepting the post and the local receipt leaves the
//!   outbox row uncertain; [`reconcile_uncertain`] reads the thread (`conversations.replies`)
//!   and records the receipt if the report is there. It never posts the report again.
//!
//! The report has five parts: outcome, what changed, checks run, checks not run, next step.
//! `completed` is the outcome the owner asked for, `degraded` is the failure, `awaiting_owner`
//! is the question. Any other run state is not settled and reports nothing.
//!
//! Every line that looks like a credential ([`looks_like_secret`]) is dropped: a settle detail
//! can quote a log line, and a credential never reaches the owner's chat.
use std::str::FromStr;

use sqlx::SqlitePool;
use tokio::sync::broadcast;
use uuid::Uuid;

use super::delivery_report;
use super::goal_delivery::{self, DeliveryRecord};
use super::memory_import::looks_like_secret;
use super::transcript::{self, Role};
use super::{ChannelProvider, RunState, SupervisorError};
use crate::report_gate::{Report, Salience};
use crate::storage::{now_rfc3339, WriteTx};

/// A report newly written for a goal that came from the phone: the daemon pushes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportNotice {
    pub goal_id: String,
    pub state: RunState,
    pub title: String,
}

/// One hub generation's phone-origin report notices (in its
/// [`super::runtime::SupervisorRuntime`]): its daemon push forwarder subscribes to them, so a
/// forwarder started with a later generation hears that generation's reports.
pub struct ReportNotices(broadcast::Sender<ReportNotice>);

impl ReportNotices {
    pub fn new() -> Self {
        Self(broadcast::channel(64).0)
    }

    /// Receives the phone-origin reports written from now on.
    pub fn subscribe(&self) -> broadcast::Receiver<ReportNotice> {
        self.0.subscribe()
    }
}

/// The request id the report of `goal_id` at `revision` in `state` is stored under, and the
/// topic key of its chat delivery: one goal revision settling one way is reported once, however
/// many times it is called. An owner hold bumps the revision, so a later hold is a new report.
pub fn report_key(goal_id: &str, revision: i64, state: RunState) -> String {
    format!("goal-report:{goal_id}:r{revision}:{}", state.as_str())
}

/// The settle state a report of a goal in `state` is stored under: a degraded goal waiting on
/// setup is its own report, so the failure after the last automatic retry is reported again.
fn report_state(state: RunState, setup_wait: bool) -> String {
    if setup_wait && state == RunState::Degraded {
        format!("{}:setup", state.as_str())
    } else {
        state.as_str().to_owned()
    }
}

/// [`report_key`] of a degraded goal waiting on setup.
pub fn setup_wait_key(goal_id: &str, revision: i64) -> String {
    format!(
        "{}:setup",
        report_key(goal_id, revision, RunState::Degraded)
    )
}

/// Whether `state` is a settle the owner must hear about.
pub fn is_settled(state: RunState) -> bool {
    matches!(
        state,
        RunState::Completed | RunState::Degraded | RunState::AwaitingOwner
    )
}

/// The outcome word of a settle, as the owner reads it.
fn outcome(state: RunState) -> Option<String> {
    match state {
        RunState::Completed => Some(crate::locale::text("완료", "completed")),
        RunState::Degraded => Some(crate::locale::text("실패", "failed")),
        RunState::AwaitingOwner => Some(crate::locale::text("확인 필요", "needs owner")),
        _ => None,
    }
}

fn next_step(state: RunState) -> String {
    let (korean, english) = match state {
        RunState::Completed => (
            "결과를 확인해 주세요. 남은 일은 없습니다.",
            "Review the result; nothing else is pending.",
        ),
        RunState::Degraded => (
            "다시 하라고 하거나 고칠 점을 알려 주세요.",
            "Tell me to retry, or give a correction.",
        ),
        _ => (
            "위 내용에 답해 주시면 이어서 합니다.",
            "Answer the question above so the goal can continue.",
        ),
    };
    crate::locale::text(korean, english)
}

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

/// The proof behind [`super::completion::VERIFIED`] is for the task's record, not for the owner.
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
    if reason.starts_with(super::completion::VERIFIED) {
        return verified_words();
    }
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
    state: RunState,
    title: &'a str,
    detail: Option<&'a str>,
    change: Option<String>,
    run: Vec<String>,
    not_run: Vec<String>,
    /// A degraded goal held for a configuration launch failure with automatic retries left: it
    /// waits on setup and is not reported as failed.
    setup_wait: bool,
    /// What finished and what did not, for a split goal.
    parts: Option<String>,
    /// The delivery of a completed goal that needs one.
    delivery: Option<DeliveryRecord>,
}

/// The headline word and next step of a goal waiting on setup.
fn setup_wait_words() -> (String, String) {
    (
        format!(
            "{}{}",
            crate::lanes::threads::ThreadStatus::Waiting.prefix(),
            crate::locale::text("설정 대기", "waiting on setup")
        ),
        crate::locale::text(
            "설정이 갖춰지면 자동으로 다시 시도해요. 바로 다시 하려면 말씀해 주세요.",
            "It retries automatically once the setup is fixed; tell me to retry now if you like.",
        ),
    )
}

/// The report body: outcome headline, then the five parts, without any line that looks like a
/// credential. Empty when the state is not a settle.
fn body_of(facts: &Facts<'_>) -> String {
    // A run that failed for good asked nothing: it reads as failed, with what he can do.
    let state = if super::run_queue::run_failed_for_good(facts.state, facts.detail) {
        RunState::Degraded
    } else {
        facts.state
    };
    let Some(word) = outcome(state) else {
        return String::new();
    };
    let (word, next) = if facts.setup_wait && facts.state == RunState::Degraded {
        setup_wait_words()
    } else {
        (word, next_step(state))
    };
    let next = match &facts.delivery {
        Some(delivery) if delivery.state.is_open() => crate::locale::text(
            "아래 전달 상태를 확인해 주세요.",
            "See the delivery line below.",
        ),
        _ => next,
    };
    let detail = facts
        .detail
        .map(str::trim)
        .filter(|detail| !detail.is_empty());
    let detail = match detail {
        Some(detail) if detail.starts_with(super::completion::VERIFIED) => verified_words(),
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

/// Salience of the report: a question is the owner's to act on, an outcome is the result of what
/// he asked for.
fn salience_of(state: RunState) -> Salience {
    if state == RunState::AwaitingOwner {
        Salience::Action
    } else {
        Salience::Result
    }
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
enum Origin {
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
async fn origin_of(pool: &SqlitePool, goal_id: &str) -> Result<Origin, SupervisorError> {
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
        Origin::App { .. } => return append_transcript(pool, &key, &body, None).await,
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

/// The most goals one pass tells the owner about one by one.
const UNCERTAIN_SINGLES: usize = 3;
/// The most goals the summary names by title.
const UNCERTAIN_TITLED: usize = 10;

/// Tells the owner, once per goal and revision, about each goal in `delivery_uncertain`; more
/// than [`UNCERTAIN_SINGLES`] new ones at once get one summary. Read from the stored state, so a
/// restart between that write and the message loses nothing. A told goal is marked in `hub_meta`
/// under its message key.
pub(crate) async fn announce_uncertain(pool: &SqlitePool) -> Result<(), SupervisorError> {
    let goals: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT g.goal_id, l.title, 'delivery-uncertain:' || g.goal_id || ':r' || g.revision
           FROM supervisor_goals g
           JOIN lanes l ON l.key = g.lane_key
          WHERE g.run_state = 'delivery_uncertain'
            AND NOT EXISTS(SELECT 1 FROM hub_meta m
                  WHERE m.key = 'delivery-uncertain:' || g.goal_id || ':r' || g.revision)
          ORDER BY g.updated_at, g.goal_id",
    )
    .fetch_all(pool)
    .await?;
    const MARK: &str = "INSERT OR IGNORE INTO hub_meta(key, value) VALUES(?, '')";
    if goals.len() <= UNCERTAIN_SINGLES {
        for (goal_id, title, key) in goals {
            let name = if looks_like_secret(&title) {
                &goal_id
            } else {
                &title
            };
            let body = format!("{name}: {}", uncertain_words(&goal_id));
            match report_line(pool, &goal_id, &key, &body).await {
                Ok(_) => {
                    sqlx::query(MARK).bind(&key).execute(pool).await?;
                }
                Err(error) => {
                    tracing::warn!(%goal_id, %error, "an uncertain delivery was not reported");
                }
            }
        }
        return Ok(());
    }
    // Every id is named, so each goal can be acted on; only the first ones carry a title.
    let listed: String = goals
        .iter()
        .enumerate()
        .map(|(index, (goal_id, title, _))| {
            if index < UNCERTAIN_TITLED && !looks_like_secret(title) {
                format!("\n- {title} ({goal_id})")
            } else {
                format!("\n- {goal_id}")
            }
        })
        .collect();
    let count = goals.len();
    let body = crate::locale::text(
        &format!("작업 {count}건은 작업자가 시작했는지 확인되지 않아 다시 보내지 않았습니다. 첫 작업자가 아직 실행 중일 수 있으니 먼저 확인해 주세요.{listed}\n다시 보내려면 '작업 다시 보내기 <id>', 그만두려면 '작업 취소 <id>'라고만 보내 주세요."),
        &format!("{count} goals were not sent again: it was not confirmed that a worker started. A first worker may still be running, so check that first.{listed}\nSend just 'resend goal <id>' to send one again, or 'cancel goal <id>' to give it up."),
    );
    // The message and every mark are one write: none is repeated and none is lost.
    let mut tx = pool.begin_write().await?;
    let batch = format!("delivery-uncertain-batch:{}", goals[0].2);
    transcript::insert(
        &mut tx,
        Role::Supervisor,
        &body,
        &[],
        &batch,
        transcript::now_ms(),
    )
    .await
    .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
    for (_, _, key) in &goals {
        sqlx::query(MARK).bind(key).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Report the settle of `goal_id` in the conversation it came from, once. Returns whether
/// something new was written; `false` when the goal is not settled, when it is already reported,
/// or when the report would be empty.
pub async fn report_settled(
    pool: &SqlitePool,
    rt: &super::SupervisorRuntime,
    goal_id: &str,
) -> Result<bool, SupervisorError> {
    // One read of the lane and its goal: the report names the lane's own title, and the settle
    // is the goal's run state (which the lane settled first, migration 0067).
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
    if !is_settled(goal.run_state) {
        return Ok(false);
    }
    // The backlog or the delivery waiting on it speaks for this failure.
    if super::run_queue::failed_for_good(pool, &goal).await?
        && super::backlog::waits_on(pool, goal_id).await?
    {
        return Ok(false);
    }
    // A finished part is reported by its parent; a part that needs the owner still asks him.
    if goal.run_state == RunState::Completed
        && super::plan_parts::parent_of(pool, goal_id).await?.is_some()
    {
        return Ok(false);
    }
    let title = view.title.clone();
    let pr: Option<(String, String)> =
        sqlx::query_as("SELECT url, state FROM lane_pull_requests WHERE lane_key = ?")
            .bind(&goal.lane_key)
            .fetch_optional(pool)
            .await?;
    let (run, mut not_run) = checks_of(pool, &goal.lane_key).await?;
    let setup_wait = goal.run_state == RunState::Degraded
        && super::launch_retry_pending(pool, goal_id, goal.state_detail.as_deref()).await?;
    let files = super::parts_finish::committed_files(pool, goal_id).await?;
    let change: Vec<String> = pr
        .map(|(url, state)| format!("pull request {url} ({state})"))
        .into_iter()
        .chain(files.map(|files| files.join(", ")))
        .collect();
    let change = (!change.is_empty()).then(|| change.join("; "));
    if goal.run_state == RunState::Completed
        && super::plan_parts::parent_of(pool, goal_id).await?.is_none()
    {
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
        .map_err(|error| SupervisorError::Storage(error.to_string()))?
        .filter(|_| goal.run_state == RunState::Completed);
    let body = body_of(&Facts {
        state: goal.run_state,
        title: &title,
        detail: goal.state_detail.as_deref(),
        change,
        run,
        not_run,
        setup_wait,
        parts: super::parts_finish::parts_summary(pool, goal_id).await?,
        delivery,
    });
    if body.trim().is_empty() {
        return Ok(false);
    }
    let key = if setup_wait && goal.run_state == RunState::Degraded {
        setup_wait_key(goal_id, goal.revision)
    } else {
        report_key(goal_id, goal.revision, goal.run_state)
    };
    let stored_state = report_state(goal.run_state, setup_wait);
    let notice = ReportNotice {
        goal_id: goal_id.to_owned(),
        state: goal.run_state,
        title: title.clone(),
    };
    let origin = origin_of(pool, goal_id).await?;
    let (provider, channel_id, thread_id, source_message_id) = match origin {
        Origin::App { phone } => {
            return append_transcript(pool, &key, &body, phone.then_some((rt.reports(), notice)))
                .await;
        }
        Origin::Chat {
            provider,
            channel_id,
            thread_id,
            source_message_id,
        } => (provider, channel_id, thread_id, source_message_id),
    };
    let session = session_of(provider, &channel_id, &thread_id, &goal.owner_principal);
    let already: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_goal_reports
                       WHERE goal_id = ? AND revision = ? AND state = ?)",
    )
    .bind(goal_id)
    .bind(goal.revision)
    .bind(&stored_state)
    .fetch_one(pool)
    .await?;
    if already {
        return Ok(false);
    }
    let mut report = Report::new(
        Uuid::new_v4().to_string(),
        "supervisor-goal",
        &key,
        salience_of(goal.run_state),
        &body,
    )
    .with_state(&format!(
        "{}:{}",
        goal.run_state.as_str(),
        goal.state_detail.as_deref().unwrap_or_default()
    ))
    .with_origin(&source_message_id);
    // A settle answers the request the owner made, so the gate must read it as a reply to him and
    // never as the hub's own unsolicited narration (which is withheld when it is not in the
    // owner's language).
    report.reply_to_owner = true;
    let mut tx = pool.begin_write().await?;
    let queued = crate::report_gate::queue_delivery_in(
        &mut tx,
        &session.storage_key(),
        &report,
        false,
        &body,
        None,
    )
    .await
    .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO supervisor_goal_reports(goal_id, revision, state, provider,
                channel_id, thread_id, origin_message_id, outbox_id, created_at)
         VALUES(?,?,?,?,?,?,?,?,?)",
    )
    .bind(goal_id)
    .bind(goal.revision)
    .bind(&stored_state)
    .bind(provider.as_str())
    .bind(&channel_id)
    .bind(&thread_id)
    .bind(&source_message_id)
    .bind(queued.1)
    .bind(now_rfc3339())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    let Some(outbox_id) = queued.1.filter(|_| inserted == 1) else {
        return Ok(false);
    };
    crate::owner_alert::post_queued(pool, outbox_id, &session.storage_key(), &body)
        .await
        .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
    Ok(true)
}

/// The report in the app transcript, idempotent on its request id. A report newly written for a
/// phone origin also raises its push notice.
async fn append_transcript(
    pool: &SqlitePool,
    key: &str,
    body: &str,
    push: Option<(&ReportNotices, ReportNotice)>,
) -> Result<bool, SupervisorError> {
    let (_, created) =
        transcript::append(pool, Role::Supervisor, body, &[], key, transcript::now_ms())
            .await
            .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
    if let Some((notices, notice)) = push.filter(|_| created) {
        // No receiver is not an error: the push is best effort, the transcript row is the report.
        if notices.0.send(notice).is_err() {
            tracing::debug!("no push forwarder is listening for goal reports");
        }
    }
    Ok(created)
}

/// Settles the reports whose post may have reached the messenger without a recorded receipt (the
/// outbox row is uncertain, or its sender died mid-post) by reading the thread: when the report's
/// headline is in it, the receipt is recorded and the row is delivered. A report not found is
/// left uncertain; it is never posted again. Returns how many reports were found.
pub async fn reconcile_uncertain(pool: &SqlitePool) -> Result<usize, SupervisorError> {
    type Row = (String, i64, String, String, String, String, i64, String);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT r.goal_id, r.revision, r.state, r.provider, r.channel_id, r.thread_id, o.id, o.text
           FROM supervisor_goal_reports r
           JOIN chat_outbox o ON o.id = r.outbox_id
          WHERE r.reconciled_at IS NULL AND r.thread_id != ''
            AND o.delivered_at IS NULL AND o.cancelled_at IS NULL
            AND (o.send_uncertain_at IS NOT NULL
                 OR (o.send_inflight IS NOT NULL
                     AND julianday(o.send_claim_until) <= julianday(?)))
          ORDER BY o.id",
    )
    .bind(now_rfc3339())
    .fetch_all(pool)
    .await?;
    let mut found = 0;
    for (goal_id, revision, state, provider, channel, thread, outbox_id, text) in rows {
        let Some(adapter) = crate::chat::adapter::adapter_for(&provider) else {
            continue;
        };
        let headline = text.lines().next().unwrap_or_default().trim().to_owned();
        let messages = match adapter.thread_messages(&channel, &thread).await {
            Ok(messages) => messages,
            Err(error) => {
                tracing::warn!(goal_id, %error, "the thread of an uncertain goal report was not read");
                continue;
            }
        };
        let Some((ts, _)) = messages.into_iter().find(|(_, message)| {
            !headline.is_empty() && message.replace('*', "").contains(&headline)
        }) else {
            continue;
        };
        let now = now_rfc3339();
        let mut tx = pool.begin_write().await?;
        sqlx::query(
            "UPDATE chat_outbox SET delivered_at = ?,
                    send_uncertain_at = COALESCE(send_uncertain_at,
                        strftime('%Y-%m-%dT%H:%M:%fZ', send_claim_until, ?)),
                    posted_channel = ?, posted_ts = ?,
                    send_claim = NULL, send_claim_until = NULL, send_inflight = NULL
              WHERE id = ? AND delivered_at IS NULL",
        )
        .bind(&now)
        .bind(crate::chat::reply::before_lease())
        .bind(&channel)
        .bind(&ts)
        .bind(outbox_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE supervisor_goal_reports SET reconciled_at = ?, posted_ts = ?
              WHERE goal_id = ? AND revision = ? AND state = ?",
        )
        .bind(&now)
        .bind(&ts)
        .bind(&goal_id)
        .bind(revision)
        .bind(&state)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        found += 1;
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use sqlx::SqlitePool;

    use super::*;
    use crate::goals::contract::RequirementSpec;
    use crate::goals::types::GoalMode;
    use crate::supervisor::admission::OperationClass;
    use crate::supervisor::{
        admit_request_bound, bind_channel, bind_project_host, create_project, ensure_identity,
        transition_goal, AdmitRequest, AdmitTerms, ChannelAddress, ExecutionKind, ExecutionTarget,
    };

    const OWNER: &str = "slack:T1:U-owner";
    const HOST: &str = "host-a";
    const REPO: &str = "/home/owner/code/ferryx";

    struct Fixture {
        pool: SqlitePool,
        rt: std::sync::Arc<crate::supervisor::SupervisorRuntime>,
        supervisor_id: String,
        project_id: String,
    }

    async fn fixture() -> Fixture {
        let pool = crate::storage::memory().await.unwrap();
        let identity = ensure_identity(&pool, OWNER).await.unwrap();
        let project = create_project(
            &pool,
            &identity.supervisor_id,
            "ferryx",
            "github.com/example/ferryx",
        )
        .await
        .unwrap();
        bind_project_host(&pool, &project.project_id, HOST, &format!("{REPO}/.git"))
            .await
            .unwrap();
        Fixture {
            pool,
            rt: crate::supervisor::SupervisorRuntime::of_test_thread(),
            supervisor_id: identity.supervisor_id,
            project_id: project.project_id,
        }
    }

    impl Fixture {
        fn request(&self, adapter: ChannelProvider, binding: Option<String>) -> AdmitRequest {
            AdmitRequest {
                supervisor_id: self.supervisor_id.clone(),
                owner_principal: OWNER.into(),
                source_adapter: adapter,
                source_message_id: format!("{}:goal-report-1", adapter.as_str()),
                body: "Finish the fetch cache".into(),
                project_id: self.project_id.clone(),
                channel_binding_id: binding,
                target: ExecutionTarget {
                    kind: ExecutionKind::Pty,
                    host_id: HOST.into(),
                },
                title: "Finish the fetch cache".into(),
                cwd: REPO.into(),
                instruction: "Finish the fetch cache and run the verifier.".into(),
                requirements: vec![RequirementSpec {
                    id: "r1".into(),
                    text: "the fetch cache is wired".into(),
                    verifier: "cargo test -p ferryx-hub passes".into(),
                }],
                mode: GoalMode::Supervised,
                turn_limit: 5,
                operation_grant: vec![OperationClass::Edit],
            }
        }

        async fn goal(&self, request: AdmitRequest) -> String {
            let admission =
                admit_request_bound(&self.pool, &self.rt, &request, &AdmitTerms::default(), None)
                    .await
                    .unwrap();
            admission.receipt.goal_id
        }
    }

    /// Moves the goal in the table the way a settle from the run would, without a live worker.
    /// A terminal state settles its lane first, in the same write order the goal path uses
    /// (migration 0067 refuses a goal that outran its lane).
    async fn settle(pool: &SqlitePool, goal_id: &str, state: RunState, detail: Option<&str>) {
        use crate::lanes::state::{
            self as lane, LaneStatus, GOAL_CANCELLED_REASON, GOAL_CONVERGED_REASON,
        };
        if state.is_terminal() {
            let goal = crate::supervisor::goal_of(pool, goal_id)
                .await
                .unwrap()
                .unwrap();
            let (target, reason) = match state {
                RunState::Completed => (LaneStatus::VerifiedDone, GOAL_CONVERGED_REASON),
                _ => (LaneStatus::Failed, GOAL_CANCELLED_REASON),
            };
            let ended = matches!(
                lane::status_of(pool, &goal.lane_key).await.unwrap(),
                Some(LaneStatus::VerifiedDone | LaneStatus::Closed | LaneStatus::Failed)
            );
            if !ended {
                lane::transition(pool, &goal.lane_key, target, Some(reason))
                    .await
                    .unwrap();
            }
        }
        sqlx::query(
            "UPDATE supervisor_goals SET run_state = ?, state_detail = ? WHERE goal_id = ?",
        )
        .bind(state.as_str())
        .bind(detail)
        .bind(goal_id)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn transcripts(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_app_transcript")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn transcript_text(pool: &SqlitePool, request_id: &str) -> String {
        sqlx::query_scalar("SELECT text FROM supervisor_app_transcript WHERE request_id = ?")
            .bind(request_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_completed_desktop_goal_is_reported_in_the_app_transcript_once() {
        let fx = fixture().await;
        let goal_id = fx.goal(fx.request(ChannelProvider::DESKTOP, None)).await;
        settle(
            &fx.pool,
            &goal_id,
            RunState::Completed,
            Some("the fetch cache is wired"),
        )
        .await;
        assert!(report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        assert_eq!(transcripts(&fx.pool).await, 1);
        let text = transcript_text(&fx.pool, &report_key(&goal_id, 1, RunState::Completed)).await;
        assert!(text.starts_with("완료: Finish the fetch cache\n"), "{text}");
        assert!(text.contains("the fetch cache is wired"), "{text}");
        assert!(!text.contains("전달:"), "a goal with no delivery: {text}");
        // The same settle again writes nothing.
        assert!(!report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        assert_eq!(transcripts(&fx.pool).await, 1);
    }

    #[tokio::test]
    async fn a_degraded_phone_goal_is_reported_in_the_app_transcript() {
        let fx = fixture().await;
        let goal_id = fx.goal(fx.request(ChannelProvider::PHONE, None)).await;
        settle(
            &fx.pool,
            &goal_id,
            RunState::Degraded,
            Some("the verifier failed"),
        )
        .await;
        assert!(report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        assert_eq!(transcripts(&fx.pool).await, 1);
        let text = transcript_text(&fx.pool, &report_key(&goal_id, 1, RunState::Degraded)).await;
        assert!(text.starts_with("실패: Finish the fetch cache\n"), "{text}");
    }

    #[tokio::test]
    async fn an_awaiting_owner_goal_is_queued_into_its_slack_thread() {
        let fx = fixture().await;
        let address = ChannelAddress {
            provider: ChannelProvider::SLACK,
            workspace_id: "T1".into(),
            account_id: "B1".into(),
            channel_id: "C1".into(),
            thread_id: "111.222".into(),
            owner_principal: OWNER.into(),
        };
        let binding = bind_channel(&fx.pool, &fx.supervisor_id, &address, None, None)
            .await
            .unwrap();
        let goal_id = fx
            .goal(fx.request(ChannelProvider::SLACK, Some(binding.binding_id.clone())))
            .await;
        let goal = super::super::goal_of(&fx.pool, &goal_id)
            .await
            .unwrap()
            .unwrap();
        // The transition hook is what reports a settle, so the goal moves the real way.
        transition_goal(
            &fx.pool,
            &fx.rt,
            &goal_id,
            goal.revision,
            goal.run_state,
            RunState::AwaitingOwner,
            Some("which project should this run in?"),
        )
        .await
        .unwrap();
        let session = session_of(ChannelProvider::SLACK, "C1", "111.222", OWNER).storage_key();
        let queued: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox WHERE session_key = ?")
                .bind(&session)
                .fetch_one(&fx.pool)
                .await
                .unwrap();
        assert_eq!(queued, 1);
        let text: String = sqlx::query_scalar("SELECT text FROM chat_outbox WHERE session_key = ?")
            .bind(&session)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
        assert!(
            text.starts_with("확인 필요: Finish the fetch cache\n"),
            "{text}"
        );
        assert_eq!(transcripts(&fx.pool).await, 0);
        // Reporting it again finds the same topic in the same state and queues nothing.
        assert!(!report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
    }

    /// A goal the owner asked for in his Telegram chat reports back in that chat, posted at
    /// settle through `reply.rs` (the test transport stands in for the Bot API), not left for
    /// the outbox retry.
    #[tokio::test]
    async fn a_telegram_goal_is_reported_in_its_private_chat_at_once() {
        struct Sent(std::sync::Mutex<Vec<(String, String)>>);
        #[async_trait::async_trait]
        impl crate::chat::router::Outbound for Sent {
            async fn send(
                &self,
                session: &crate::chat::session::SessionKey,
                text: &str,
            ) -> crate::error::Result<()> {
                self.0
                    .lock()
                    .unwrap()
                    .push((session.storage_key(), text.to_owned()));
                Ok(())
            }
        }
        let fx = fixture().await;
        let address = ChannelAddress {
            provider: ChannelProvider::TELEGRAM,
            workspace_id: String::new(),
            account_id: String::new(),
            channel_id: "4242".into(),
            thread_id: String::new(),
            owner_principal: OWNER.into(),
        };
        let binding = bind_channel(&fx.pool, &fx.supervisor_id, &address, None, None)
            .await
            .unwrap();
        let goal_id = fx
            .goal(fx.request(ChannelProvider::TELEGRAM, Some(binding.binding_id)))
            .await;
        settle(
            &fx.pool,
            &goal_id,
            RunState::Completed,
            Some("the fetch cache is wired"),
        )
        .await;
        let sent = std::sync::Arc::new(Sent(std::sync::Mutex::new(Vec::new())));
        let reported = crate::chat::reply::with_transport(
            sent.clone(),
            report_settled(&fx.pool, &fx.rt, &goal_id),
        )
        .await
        .unwrap();
        assert!(reported);
        let session = session_of(ChannelProvider::TELEGRAM, "4242", "", OWNER);
        assert_eq!(
            (
                session.platform.as_str(),
                session.channel_id.as_str(),
                session.user_id.as_str()
            ),
            ("telegram", "4242", "4242")
        );
        let posted = sent.0.lock().unwrap().clone();
        assert_eq!(posted.len(), 1, "{posted:?}");
        assert_eq!(posted[0].0, session.storage_key());
        assert!(
            posted[0].1.starts_with("완료: Finish the fetch cache\n"),
            "{}",
            posted[0].1
        );
        let (platform, delivered): (String, Option<String>) =
            sqlx::query_as("SELECT platform, delivered_at FROM chat_outbox WHERE session_key = ?")
                .bind(session.storage_key())
                .fetch_one(&fx.pool)
                .await
                .unwrap();
        assert_eq!(platform, "telegram");
        assert!(
            delivered.is_some(),
            "posted at settle, not left for the retry"
        );
        assert_eq!(transcripts(&fx.pool).await, 0);
    }

    #[tokio::test]
    async fn a_running_goal_reports_nothing() {
        let fx = fixture().await;
        let goal_id = fx.goal(fx.request(ChannelProvider::DESKTOP, None)).await;
        settle(&fx.pool, &goal_id, RunState::Running, Some("working")).await;
        assert!(!report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        assert_eq!(transcripts(&fx.pool).await, 0);
    }

    #[tokio::test]
    async fn a_credential_line_never_reaches_the_report() {
        let fx = fixture().await;
        let goal_id = fx.goal(fx.request(ChannelProvider::DESKTOP, None)).await;
        settle(
            &fx.pool,
            &goal_id,
            RunState::Degraded,
            Some("the verifier failed\n-----BEGIN PRIVATE KEY-----\nabc123"),
        )
        .await;
        assert!(report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        let text = transcript_text(&fx.pool, &report_key(&goal_id, 1, RunState::Degraded)).await;
        assert!(text.contains("the verifier failed"), "{text}");
        assert!(!text.contains("BEGIN"), "{text}");
    }

    async fn slack_goal(fx: &Fixture) -> (String, String) {
        let address = ChannelAddress {
            provider: ChannelProvider::SLACK,
            workspace_id: "T1".into(),
            account_id: "B1".into(),
            channel_id: "C1".into(),
            thread_id: "111.222".into(),
            owner_principal: OWNER.into(),
        };
        let binding = bind_channel(&fx.pool, &fx.supervisor_id, &address, None, None)
            .await
            .unwrap();
        let goal_id = fx
            .goal(fx.request(ChannelProvider::SLACK, Some(binding.binding_id)))
            .await;
        let session = session_of(ChannelProvider::SLACK, "C1", "111.222", OWNER).storage_key();
        (goal_id, session)
    }

    async fn outbox_texts(pool: &SqlitePool, session: &str) -> Vec<String> {
        sqlx::query_scalar("SELECT text FROM chat_outbox WHERE session_key = ? ORDER BY id")
            .bind(session)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_report_has_five_parts_and_unmet_requirements_are_checks_not_run() {
        let fx = fixture().await;
        let goal_id = fx.goal(fx.request(ChannelProvider::DESKTOP, None)).await;
        settle(&fx.pool, &goal_id, RunState::Completed, Some("wired")).await;
        report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap();
        let text = transcript_text(&fx.pool, &report_key(&goal_id, 1, RunState::Completed)).await;
        for part in [
            "결과: wired",
            "바뀐 것:",
            "확인한 것: 없음",
            "확인하지 못한 것: ",
            "다음:",
        ] {
            assert!(text.contains(part), "{part} missing from {text}");
        }
    }

    #[tokio::test]
    async fn a_phone_goal_reports_in_the_app_transcript_and_raises_one_push_notice() {
        let fx = fixture().await;
        let goal_id = fx.goal(fx.request(ChannelProvider::PHONE, None)).await;
        let mut notices = fx.rt.reports().subscribe();
        settle(&fx.pool, &goal_id, RunState::Completed, Some("wired")).await;
        assert!(report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        assert!(!report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        let mut mine = Vec::new();
        while let Ok(notice) = notices.try_recv() {
            if notice.goal_id == goal_id {
                mine.push(notice);
            }
        }
        assert_eq!(mine.len(), 1, "one notice, none on replay: {mine:?}");
        assert_eq!(mine[0].state, RunState::Completed);
        assert_eq!(transcripts(&fx.pool).await, 1);
    }

    /// A push forwarder started with a later hub generation hears that generation's reports; the
    /// forwarder of an ended generation hears none of them.
    #[tokio::test]
    async fn a_report_notice_reaches_only_its_own_generations_forwarder() {
        let fx = fixture().await;
        let ended = crate::supervisor::SupervisorRuntime::new();
        let current = crate::supervisor::SupervisorRuntime::new();
        let mut ended_notices = ended.reports().subscribe();
        let mut current_notices = current.reports().subscribe();
        let goal_id = fx.goal(fx.request(ChannelProvider::PHONE, None)).await;
        settle(&fx.pool, &goal_id, RunState::Completed, Some("wired")).await;
        assert!(report_settled(&fx.pool, &current, &goal_id).await.unwrap());
        let notice =
            tokio::time::timeout(std::time::Duration::from_secs(5), current_notices.recv())
                .await
                .expect("the current generation's notice arrives")
                .expect("the channel is open");
        assert_eq!(
            (notice.goal_id.as_str(), notice.state),
            (goal_id.as_str(), RunState::Completed)
        );
        assert!(
            ended_notices.try_recv().is_err(),
            "the ended generation's forwarder heard nothing"
        );
    }

    /// With no generation running, a report is written through the fallback runtime, whose
    /// notices the daemon forwards for its whole life: the phone push is not lost.
    #[tokio::test]
    async fn a_report_written_between_generations_reaches_the_fallback_forwarder() {
        let _current = crate::supervisor::runtime::CURRENT_TESTS.lock().await;
        let fx = fixture().await;
        let mut forwarded = crate::supervisor::SupervisorRuntime::fallback()
            .reports()
            .subscribe();
        let goal_id = fx.goal(fx.request(ChannelProvider::PHONE, None)).await;
        settle(&fx.pool, &goal_id, RunState::Completed, Some("wired")).await;
        let between = crate::supervisor::SupervisorRuntime::current();
        assert_eq!(
            between.id(),
            crate::supervisor::SupervisorRuntime::fallback().id()
        );
        assert!(report_settled(&fx.pool, &between, &goal_id).await.unwrap());
        let notice = loop {
            let notice = tokio::time::timeout(std::time::Duration::from_secs(5), forwarded.recv())
                .await
                .expect("the notice reaches the fallback forwarder")
                .expect("the channel is open");
            if notice.goal_id == goal_id {
                break notice;
            }
        };
        assert_eq!(notice.state, RunState::Completed);
    }

    #[tokio::test]
    async fn a_desktop_goal_raises_no_push_notice() {
        let fx = fixture().await;
        let goal_id = fx.goal(fx.request(ChannelProvider::DESKTOP, None)).await;
        let mut notices = fx.rt.reports().subscribe();
        settle(&fx.pool, &goal_id, RunState::Degraded, Some("failed")).await;
        report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap();
        while let Ok(notice) = notices.try_recv() {
            assert_ne!(notice.goal_id, goal_id);
        }
    }

    #[tokio::test]
    async fn each_settle_kind_of_a_slack_goal_is_queued_in_its_thread_once() {
        for (state, headline) in [
            (RunState::Completed, "완료: Finish the fetch cache"),
            (RunState::Degraded, "실패: Finish the fetch cache"),
        ] {
            let fx = fixture().await;
            let (goal_id, session) = slack_goal(&fx).await;
            settle(&fx.pool, &goal_id, state, Some("detail")).await;
            assert!(report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
            assert!(
                !report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap(),
                "replay after a restart"
            );
            let texts = outbox_texts(&fx.pool, &session).await;
            assert_eq!(texts.len(), 1, "{texts:?}");
            assert!(texts[0].starts_with(headline), "{}", texts[0]);
            assert_eq!(
                transcripts(&fx.pool).await,
                0,
                "the report goes to the thread, not the app"
            );
        }
    }

    #[tokio::test]
    async fn a_second_owner_hold_of_a_new_revision_is_a_new_report() {
        let fx = fixture().await;
        let (goal_id, session) = slack_goal(&fx).await;
        settle(
            &fx.pool,
            &goal_id,
            RunState::AwaitingOwner,
            Some("which project?"),
        )
        .await;
        assert!(report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        sqlx::query("UPDATE supervisor_goals SET revision = 3 WHERE goal_id = ?")
            .bind(&goal_id)
            .execute(&fx.pool)
            .await
            .unwrap();
        assert!(report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        assert_eq!(outbox_texts(&fx.pool, &session).await.len(), 2);
    }

    #[cfg(feature = "hub-slack")]
    async fn uncertain_report(fx: &Fixture) -> (String, i64) {
        let (goal_id, session) = slack_goal(fx).await;
        settle(&fx.pool, &goal_id, RunState::Completed, Some("wired")).await;
        report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap();
        let outbox: i64 = sqlx::query_scalar("SELECT id FROM chat_outbox WHERE session_key = ?")
            .bind(&session)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
        // Slack accepted the post, the hub died before it wrote the receipt.
        sqlx::query("UPDATE chat_outbox SET send_uncertain_at = ?, send_inflight = 0 WHERE id = ?")
            .bind(now_rfc3339())
            .bind(outbox)
            .execute(&fx.pool)
            .await
            .unwrap();
        (goal_id, outbox)
    }

    #[cfg(feature = "hub-slack")]
    fn posted(calls: &crate::chat::slack_web::mock::Calls) -> usize {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _)| method == "chat.postMessage")
            .count()
    }

    #[cfg(feature = "hub-slack")]
    #[tokio::test]
    async fn an_uncertain_report_found_in_the_thread_is_recorded_and_never_reposted() {
        let fx = fixture().await;
        let (_, outbox) = uncertain_report(&fx).await;
        let replies = serde_json::json!({"ok": true, "messages": [
            {"ts": "111.222", "text": "Finish the fetch cache"},
            {"ts": "111.333", "text": "완료: Finish the fetch cache\n결과: wired"}]});
        let (base, calls) = crate::chat::slack_web::mock::serve_scripted(
            "B1",
            vec![("conversations.replies", vec![replies])],
        )
        .await;
        crate::chat::slack::with_test_api(base, "xoxb-test".into(), async {
            assert_eq!(reconcile_uncertain(&fx.pool).await.unwrap(), 1);
            assert_eq!(reconcile_uncertain(&fx.pool).await.unwrap(), 0);
        })
        .await;
        let (delivered, ts): (bool, Option<String>) = sqlx::query_as(
            "SELECT delivered_at IS NOT NULL, posted_ts FROM chat_outbox WHERE id = ?",
        )
        .bind(outbox)
        .fetch_one(&fx.pool)
        .await
        .unwrap();
        assert_eq!((delivered, ts.as_deref()), (true, Some("111.333")));
        assert_eq!(
            posted(&calls),
            0,
            "reconciliation reads the thread and never posts"
        );
    }

    #[cfg(feature = "hub-slack")]
    #[tokio::test]
    async fn an_uncertain_report_missing_from_the_thread_stays_uncertain_and_is_not_reposted() {
        let fx = fixture().await;
        let (_, outbox) = uncertain_report(&fx).await;
        let replies = serde_json::json!({"ok": true, "messages": [{"ts": "111.222", "text": "Finish the fetch cache"}]});
        let (base, calls) = crate::chat::slack_web::mock::serve_scripted(
            "B1",
            vec![("conversations.replies", vec![replies])],
        )
        .await;
        crate::chat::slack::with_test_api(base, "xoxb-test".into(), async {
            assert_eq!(reconcile_uncertain(&fx.pool).await.unwrap(), 0);
            let sent = crate::chat::reply::flush_stale(
                &fx.pool,
                chrono::Duration::zero(),
                chrono::Duration::days(1),
            )
            .await
            .unwrap();
            assert_eq!(sent, 0, "an uncertain row is excluded from the retry");
        })
        .await;
        let status = crate::control::report_status_reply(&fx.pool, outbox).await;
        assert_eq!(status["delivery"], "uncertain");
        assert_eq!(posted(&calls), 0);
    }

    const FIVE_PARTS: [&str; 5] = [
        "결과: which project?",
        "바뀐 것:",
        "확인한 것:",
        "확인하지 못한 것:",
        "다음:",
    ];

    #[tokio::test]
    async fn an_app_needs_owner_settle_posts_one_five_part_report_and_a_replay_adds_none() {
        let fx = fixture().await;
        let goal_id = fx.goal(fx.request(ChannelProvider::DESKTOP, None)).await;
        settle(
            &fx.pool,
            &goal_id,
            RunState::AwaitingOwner,
            Some("which project?"),
        )
        .await;
        assert!(report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        let text =
            transcript_text(&fx.pool, &report_key(&goal_id, 1, RunState::AwaitingOwner)).await;
        assert!(
            text.starts_with("확인 필요: Finish the fetch cache\n"),
            "{text}"
        );
        for part in FIVE_PARTS {
            assert!(text.contains(part), "{part} missing from {text}");
        }
        // The same settle called again, as after a restart, writes no second row.
        assert!(!report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        assert_eq!(transcripts(&fx.pool).await, 1);
    }

    #[tokio::test]
    async fn a_phone_needs_owner_settle_posts_one_report_and_one_push_notice_and_a_replay_adds_none(
    ) {
        let fx = fixture().await;
        let goal_id = fx.goal(fx.request(ChannelProvider::PHONE, None)).await;
        let mut notices = fx.rt.reports().subscribe();
        settle(
            &fx.pool,
            &goal_id,
            RunState::AwaitingOwner,
            Some("which project?"),
        )
        .await;
        assert!(report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        assert!(!report_settled(&fx.pool, &fx.rt, &goal_id).await.unwrap());
        let text =
            transcript_text(&fx.pool, &report_key(&goal_id, 1, RunState::AwaitingOwner)).await;
        for part in FIVE_PARTS {
            assert!(text.contains(part), "{part} missing from {text}");
        }
        assert_eq!(transcripts(&fx.pool).await, 1);
        let mut mine = Vec::new();
        while let Ok(notice) = notices.try_recv() {
            if notice.goal_id == goal_id {
                mine.push(notice.state);
            }
        }
        assert_eq!(
            mine,
            vec![RunState::AwaitingOwner],
            "one push notice, none on replay"
        );
    }
}
