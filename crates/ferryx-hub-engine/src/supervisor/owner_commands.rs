//! The owner's direct commands: stop everything, resume, status, autonomy rules, usage limits,
//! the backlog and delivery.
//! They are matched and run by the hub itself before any model call, so they work from every
//! channel and the app while the supervisor's core is down. Only a whole message that is exactly
//! a command counts, and callers pass only the owner's own words (never forwarded, webhook or
//! agent text).

use std::sync::{Arc, LazyLock};

use chrono::Utc;
use sqlx::SqlitePool;
use tokio::sync::watch;

use super::admission::ActorContext;
use super::autonomy_rules::{self, Action, Decision};
use super::delivery_report;
use super::goal_delivery::{self, Mode};
use super::orchestration::AgentHost;
use super::owner_decision::{self, OwnerDecision};
use super::questions;
use super::run_queue::{RunQueue, RUN_UNCONFIRMED};
use super::usage_limits::{self, Scope};
use super::{RunState, SupervisorRuntime};
use crate::agent_control::{AgentControl, AgentOp, LOCAL_HOST_ID};
use crate::chat::turns::CommandReply;
use crate::error::{HubError, Result};
use crate::running_bot::BotSlot;
use crate::storage::{now_rfc3339, WriteTx};

static HOST: BotSlot<Arc<dyn AgentHost>> = BotSlot::new();
static CONTROL: BotSlot<Arc<dyn AgentControl>> = BotSlot::new();
static QUEUE: BotSlot<RunQueue> = BotSlot::new();

/// `hub_meta`: when the stop that the last "resume" lifted was said, for the questions the reply to
/// that "resume" shows ([`questions::shown_to`]).
pub(super) const STOP_LIFTED_KEY: &str = "owner_stop_lifted";

/// Raised after each change of what the computers of a bot settle between them, of whichever hub in
/// this process: a stop or a resume, a harness fence, a line for the owner that is delivered. The
/// holder publishes a checkpoint on it, so a computer that takes over knows it too.
static STOP_CHANGES: LazyLock<watch::Sender<()>> = LazyLock::new(|| watch::channel(()).0);

/// Hears each change of the stop. Subscribe before reading [`is_stopped`], so a stop said after
/// the read is not missed.
pub fn stop_changes() -> watch::Receiver<()> {
    STOP_CHANGES.subscribe()
}

/// Tells everything that listens on [`stop_changes`] to read the stop again.
pub fn announce_stop_change() {
    STOP_CHANGES.send_replace(());
}

/// How long a stop waits for the turns it ended to be settled before it answers.
const SETTLE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    /// How long the stops of a test wait for the turns they end.
    pub static SETTLE_WITHIN: std::time::Duration;
    /// Set for a pass of [`super::obligations::show_reopened`] right before a reply takes the
    /// questions it shows.
    pub static PASS_BEFORE_REPLY: ();
}

/// Waits until `turns` are settled, at most [`SETTLE_WAIT`]; how many are not.
async fn settled(turns: Vec<crate::chat::turns::StoppedTurn>) -> usize {
    let within = SETTLE_WAIT;
    #[cfg(any(test, feature = "test-support"))]
    let within = SETTLE_WITHIN.try_with(|wait| *wait).unwrap_or(within);
    crate::chat::turns::settled(turns, within).await
}

/// Gives "stop everything" the host whose runs it must stop.
pub fn install_agent_host(host: Arc<dyn AgentHost>) {
    HOST.set(host);
}

/// Gives "stop everything" the control that stops workers running in terminal panes.
pub fn install_agent_control(control: Arc<dyn AgentControl>) {
    CONTROL.set(control);
}

/// The control [`install_agent_control`] gave the bot running now.
pub(crate) fn agent_control() -> Option<Arc<dyn AgentControl>> {
    CONTROL.get()
}

/// Gives `answer <code> ...` the queue whose runs ask.
pub fn install_run_queue(queue: RunQueue) {
    QUEUE.set(queue);
}

/// The queue [`install_run_queue`] gave the bot running now.
pub fn run_queue() -> Option<RunQueue> {
    QUEUE.get()
}

/// `answer <code> <reply>`, with the reply as written.
fn parse_answer(text: &str) -> Option<(&str, &str)> {
    let (verb, rest) = text.trim().split_once(char::is_whitespace)?;
    if !(verb.eq_ignore_ascii_case("answer") || verb == "답") {
        return None;
    }
    let (code, reply) = rest.trim().split_once(char::is_whitespace)?;
    Some((code, reply.trim()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Command {
    Stop,
    Resume,
    Status,
    Rules,
    Backlog,
    PauseBacklog,
    ResumeBacklog,
    Rule {
        action: Action,
        /// `None` removes the rule.
        decision: Option<Decision>,
        project: Option<String>,
    },
    Limit {
        scope: Scope,
        max_tokens: Option<i64>,
    },
    DeliveryMode {
        /// `None` goes back to the default.
        mode: Option<Mode>,
        project: Option<String>,
    },
    RetryDelivery {
        goal_id: String,
    },
    AnswerDelivery {
        goal_id: String,
        approve: bool,
    },
    ResendGoal {
        goal_id: String,
    },
    CancelGoal {
        goal_id: String,
    },
}

/// Whether `word` can only be meant as a goal id, so "deliver yes please" stays conversation.
fn is_goal_id(word: &str) -> bool {
    word.len() >= 8
        && word.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
        && word.chars().any(|c| c.is_ascii_digit())
}

fn parse(text: &str) -> Option<Command> {
    let line = text.trim().trim_end_matches(['.', '!', '?']).to_lowercase();
    match line.as_str() {
        "stop everything" | "stop all" | "모두 멈춰" | "전부 멈춰" | "다 멈춰" => {
            return Some(Command::Stop)
        }
        "resume" | "resume everything" | "다시 시작" | "재개" => {
            return Some(Command::Resume)
        }
        "status" | "상태" => return Some(Command::Status),
        "rules" | "autonomy rules" | "규칙 목록" => return Some(Command::Rules),
        "backlog" | "백로그" => return Some(Command::Backlog),
        "pause backlog" | "백로그 일시정지" | "백로그 멈춰" => {
            return Some(Command::PauseBacklog)
        }
        "resume backlog" | "백로그 재개" => return Some(Command::ResumeBacklog),
        _ => {}
    }
    let words: Vec<&str> = line.split_whitespace().collect();
    match words.as_slice() {
        ["retry", "delivery", id] | ["전달", "재시도", id] if is_goal_id(id) => {
            Some(Command::RetryDelivery {
                goal_id: (*id).to_owned(),
            })
        }
        ["resend", "goal", id] | ["작업", "다시", "보내기", id] if is_goal_id(id) => {
            Some(Command::ResendGoal {
                goal_id: (*id).to_owned(),
            })
        }
        ["cancel", "goal", id] | ["작업", "취소", id] if is_goal_id(id) => {
            Some(Command::CancelGoal {
                goal_id: (*id).to_owned(),
            })
        }
        ["deliver", verb @ ("yes" | "no"), id] | ["전달", verb @ ("승인" | "거절"), id]
            if is_goal_id(id) =>
        {
            Some(Command::AnswerDelivery {
                goal_id: (*id).to_owned(),
                approve: matches!(*verb, "yes" | "승인"),
            })
        }
        [head @ ("deliver" | "전달"), mode, rest @ ..] => {
            let korean = *head == "전달";
            let mode = match (korean, *mode) {
                (false, "local") | (true, "로컬") => Some(Mode::Local),
                (false, "push") | (true, "푸시") => Some(Mode::LocalPush),
                (false, "pr") | (true, "pr") => Some(Mode::Pr),
                (false, "default") | (true, "기본") => None,
                _ => return None,
            };
            let marker = if korean { "프로젝트" } else { "for" };
            let project = match rest {
                [] => None,
                [first, name @ ..] if *first == marker && !name.is_empty() => Some(name.join(" ")),
                _ => return None,
            };
            Some(Command::DeliveryMode { mode, project })
        }
        ["limit", scope @ ("goal" | "day"), amount] => {
            let scope = if *scope == "goal" {
                Scope::Goal
            } else {
                Scope::Day
            };
            let max_tokens = match *amount {
                "off" => None,
                number => Some(number.parse::<i64>().ok().filter(|max| *max > 0)?),
            };
            Some(Command::Limit { scope, max_tokens })
        }
        [verb @ ("allow" | "ask" | "deny" | "forget"), action, rest @ ..] => {
            let action = match *action {
                "push" => Action::PushBranch,
                "pr" => Action::OpenPr,
                name => Action::parse(name)?,
            };
            let project = match rest {
                [] => None,
                ["for", name @ ..] if !name.is_empty() => Some(name.join(" ")),
                _ => return None,
            };
            Some(Command::Rule {
                action,
                decision: Decision::parse(verb),
                project,
            })
        }
        _ => None,
    }
}

/// Whether `text` is "stop everything" (`true`) or "resume" (`false`); `None` for anything else.
pub(super) fn stop_or_resume(text: &str) -> Option<bool> {
    match parse(text)? {
        Command::Stop => Some(true),
        Command::Resume => Some(false),
        _ => None,
    }
}

pub async fn is_stopped(pool: &SqlitePool) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM supervisor_stop)")
            .fetch_one(pool)
            .await?,
    )
}

/// The reply to an ordinary app message under a stop, in place of a turn that cannot start.
pub async fn stopped_notice(pool: &SqlitePool) -> Option<String> {
    // An unreadable stop state leaves the message to the turn, which reports the failure.
    is_stopped(pool).await.unwrap_or(false).then(|| {
        crate::locale::text(
            "모두 멈춘 상태라 이 메시지는 처리하지 않았습니다. '재개'라고 한 뒤 다시 보내 주세요.",
            "Everything is stopped, so this message was not handled. Say 'resume', then send it again.",
        )
    })
}

/// Keeps the questions that the command `text` gives back for the reply to it. Take it before the
/// command runs and hold it until that reply is stored, then call
/// [`super::obligations::show_reopened`] for what the reply left out. `None` when `text` is no
/// command.
pub fn hold_questions(text: &str) -> Option<CommandReply> {
    parse(text).map(|_| CommandReply::begin())
}

/// Whether the hub's own answer to `text` may come between a question and the owner's answer to it:
/// he stops or resumes everything, or a stop is in force and his answer has to wait for "resume".
pub async fn hides_question(pool: &SqlitePool, text: &str) -> bool {
    matches!(parse(text), Some(Command::Stop | Command::Resume))
        || is_stopped(pool).await.unwrap_or(false)
}

/// `said`, the hub's own answer to `actor`'s message, with the open question the message was sent
/// under when `said` would hide it ([`hides_question`]): the number the owner sends after "resume"
/// still answers it.
pub async fn with_question(
    pool: &SqlitePool,
    actor: &ActorContext,
    conversation: &questions::Conversation,
    reference: Option<&questions::Reference>,
    said: String,
) -> String {
    if !hides_question(pool, &actor.source_body).await {
        return said;
    }
    #[cfg(any(test, feature = "test-support"))]
    if PASS_BEFORE_REPLY.try_with(|()| ()).is_ok() {
        Box::pin(super::obligations::show_reopened(pool)).await;
    }
    match questions::shown_to(pool, actor, conversation, reference).await {
        Ok(Some(question)) => format!("{said}\n\n{question}"),
        Ok(None) => said,
        Err(error) => {
            tracing::warn!(%error, "the question before a stop was not shown again");
            said
        }
    }
}

/// Work that is running now: hub runs and terminal workers with a dispatch in flight.
pub async fn live_runs(pool: &SqlitePool) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM supervisor_goal_runs WHERE state = 'running')
              + (SELECT COUNT(*) FROM supervisor_dispatches
                  WHERE state IN ('claimed','accepted','started'))",
    )
    .fetch_one(pool)
    .await?)
}

/// What a stop did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Stopped {
    pub stopped: usize,
    /// Runs or workers that could not be told to stop, each with why.
    pub failed: Vec<String>,
}

/// Blocks every new start until [`resume`], then stops all live runs. A question that a turn ended
/// here gives back is shown to the owner where he was asked.
pub async fn stop_all(pool: &SqlitePool) -> Result<Stopped> {
    let outcome = stop_work(pool).await?;
    Box::pin(super::obligations::show_reopened(pool)).await;
    Ok(outcome)
}

/// [`stop_all`] for the owner's "stop everything", whose reply shows such a question
/// ([`with_question`]); whoever posts that reply shows what it left out.
async fn stop_work(pool: &SqlitePool) -> Result<Stopped> {
    // The block is committed first, so nothing starts while the live runs are being stopped.
    let mut tx = pool.begin_write().await?;
    owner_decision::say(&mut tx, true).await?;
    tx.commit().await?;
    end_live_work(pool).await
}

/// Ends what runs here once a stop is committed.
async fn end_live_work(pool: &SqlitePool) -> Result<Stopped> {
    let now = now_rfc3339();
    // Counted before the signal, which ends them.
    let here = crate::cron_pin::current();
    let jobs = match crate::schedule::running_jobs(pool, &here).await {
        Ok(jobs) => jobs,
        Err(error) => {
            tracing::warn!(%error, "the scheduled jobs a stop ends were not counted");
            0
        }
    };
    announce_stop_change();
    let runs: Vec<(String, Option<String>)> = sqlx::query_as(
        "UPDATE supervisor_goal_runs SET state = 'stopped', ended_at = ?
          WHERE state = 'running' RETURNING run_id, fap_thread",
    )
    .bind(&now)
    .fetch_all(pool)
    .await?;
    let workers: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT DISTINCT b.goal_id, b.host_id, b.provider_session_id
           FROM supervisor_execution_bindings b
           JOIN supervisor_dispatches d
             ON d.goal_id = b.goal_id AND d.generation = b.generation
            AND d.provider_session_id = b.provider_session_id
          WHERE d.state = 'started'
            AND NOT EXISTS(SELECT 1 FROM supervisor_goal_runs r
                 WHERE r.fap_thread = b.provider_session_id)",
    )
    .fetch_all(pool)
    .await?;
    let mut outcome = Stopped {
        stopped: jobs,
        ..Stopped::default()
    };
    // A bot turn already under way is work too.
    let turns = crate::chat::turns::stop_all(crate::chat::turns::current_key().as_deref());
    outcome.stopped += turns.len();
    if let Some(core) = super::core_agent::installed() {
        outcome.failed.extend(core.stop_running_turns().await);
    }
    let host = HOST.get();
    for (run_id, thread) in runs {
        // A run without a thread never reached its harness; marking it stopped is all.
        let result = match (thread, &host) {
            (None, _) => Ok(()),
            (Some(thread), Some(host)) => host.stop(&thread).await.map_err(|e| e.to_string()),
            (Some(_), None) => Err("no agent host is running".to_owned()),
        };
        match result {
            Ok(()) => outcome.stopped += 1,
            Err(why) => outcome.failed.push(format!("run {run_id}: {why}")),
        }
    }
    let control = CONTROL.get();
    for (goal_id, host_id, session_id) in workers {
        let Some(control) = &control else {
            outcome
                .failed
                .push(format!("pane {session_id}: agent control is not available"));
            continue;
        };
        let op = AgentOp::Stop {
            session_id: session_id.clone(),
            request_id: format!("{goal_id}-stop-all-{now}"),
        };
        let remote = (host_id != LOCAL_HOST_ID).then_some(host_id.as_str());
        match control.execute(remote, op).await {
            Ok(_) => outcome.stopped += 1,
            Err(error) => outcome.failed.push(format!("pane {session_id}: {error}")),
        }
    }
    // The question a stopped turn was answering is the owner's again once that turn is settled, and
    // the reply to the stop shows it ([`with_question`]).
    let unsettled = settled(turns).await;
    if unsettled > 0 {
        outcome
            .failed
            .push(format!("{unsettled} turn(s) are still ending"));
    }
    Ok(outcome)
}

/// Lifts a stop, every harness fence known here and the quota block of every lane; returns whether
/// there was any. It is recorded without a stop too: another computer may still hold an older one
/// this hub never heard of.
pub async fn resume(pool: &SqlitePool) -> Result<bool> {
    let mut tx = pool.begin_write().await?;
    let held = owner_decision::read(&mut tx, "main").await?.fenced()
        || crate::spend_guard::any_lane_quota_blocked(&mut *tx).await?;
    sqlx::query(
        "INSERT INTO hub_meta(key, value) SELECT ?, stopped_at FROM supervisor_stop WHERE true
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(STOP_LIFTED_KEY)
    .execute(&mut *tx)
    .await?;
    let stopped = owner_decision::say(&mut tx, false).await?;
    tx.commit().await?;
    announce_stop_change();
    // Cron jobs that fell due under the stop run now.
    crate::schedule::poke_scheduler();
    Ok(stopped || held)
}

/// The owner's last decision, as a standby asks this holder for it.
pub async fn stop_state(pool: &SqlitePool) -> Result<OwnerDecision> {
    let mut conn = pool.acquire().await?;
    owner_decision::read(&mut conn, "main").await
}

/// Settles the decision the holder answered to this standby ([`stop_state`]) with the one known
/// here. Returns the one that counts when the holder has yet to hear it.
pub async fn take_holder_stop(
    pool: &SqlitePool,
    holders: &OwnerDecision,
) -> Result<Option<OwnerDecision>> {
    let mut tx = pool.begin_write().await?;
    let merged = owner_decision::merge(&mut tx, holders, true).await?;
    tx.commit().await?;
    if merged.changed {
        announce_stop_change();
    }
    if merged.moved || merged.wake {
        crate::schedule::poke_scheduler();
    }
    let last = merged.decision;
    Ok((last != *holders).then_some(last))
}

/// Settles, on the holder, the decision a standby has for it ([`take_holder_stop`]) with its own.
/// A stop taken ends what runs here.
pub async fn take_standby_stop(pool: &SqlitePool, standbys: &OwnerDecision) -> Result<()> {
    let mut tx = pool.begin_write().await?;
    let merged = owner_decision::merge(&mut tx, standbys, false).await?;
    tx.commit().await?;
    if merged.changed {
        announce_stop_change();
    }
    if merged.moved || merged.wake {
        crate::schedule::poke_scheduler();
    }
    if !merged.moved || !merged.decision.stopped() {
        return Ok(());
    }
    // Not the standby's to wait for: its request may end before the turns do.
    let pool = pool.clone();
    crate::running_bot::spawn(async move {
        match end_live_work(&pool).await {
            Ok(outcome) if outcome.failed.is_empty() => {}
            Ok(outcome) => {
                let failed = outcome.failed.join("; ");
                tracing::warn!(%failed, "a stop from another computer left work running");
            }
            Err(error) => {
                tracing::warn!(%error, "a stop from another computer did not end the running work");
            }
        }
        // No reply here shows the questions the ended turns gave back.
        super::obligations::show_reopened(&pool).await;
    });
    Ok(())
}

/// The enabled scheduled jobs that run on the owner's other computers. This hub cannot tell
/// whether such a computer has heard of a stop: one that is out of reach goes on until it connects.
pub(super) async fn jobs_elsewhere(
    pool: &SqlitePool,
    here: &crate::cron_pin::Pinning,
) -> Result<Vec<String>> {
    // Without an account machine id there is no other computer.
    let Some(machine) = &here.machine else {
        return Ok(Vec::new());
    };
    Ok(sqlx::query_scalar(
        "SELECT id FROM scheduled_jobs WHERE enabled = 1 AND machine_id <> ? ORDER BY id",
    )
    .bind(machine)
    .fetch_all(pool)
    .await?)
}

async fn status(pool: &SqlitePool) -> Result<String> {
    let stopped = is_stopped(pool).await?;
    let core_up = crate::chat::owner_turn::engine().is_some();
    let live = live_runs(pool).await?;
    let queued: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_goal_runs WHERE state = 'queued'")
            .fetch_one(pool)
            .await?;
    let open: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_goals WHERE run_state NOT IN ('completed','cancelled')",
    )
    .fetch_one(pool)
    .await?;
    let used = usage_limits::used_today(pool, Utc::now()).await?;
    let limit = usage_limits::limit(pool, Scope::Day)
        .await?
        .map_or_else(String::new, |max| format!(" / {max}"));
    let pick = |yes: bool, a: [&'static str; 2], b: [&'static str; 2]| if yes { a } else { b };
    let work = pick(stopped, ["모두 멈춤", "stopped"], ["동작 중", "active"]);
    let core = pick(core_up, ["정상", "up"], ["멈춤", "down"]);
    Ok(crate::locale::text(
        &format!(
            "상태: {}, 두뇌 {}. 실행 {live}, 대기 {queued}, 열린 작업 {open}. 오늘 사용량 {used}{limit} 토큰.",
            work[0], core[0]
        ),
        &format!(
            "Status: {}, core {}. Running {live}, queued {queued}, open tasks {open}. Used today: {used}{limit} tokens.",
            work[1], core[1]
        ),
    ))
}

async fn project_id(pool: &SqlitePool, name: &str) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT project_id FROM supervisor_projects WHERE lower(name) = ?")
            .bind(name)
            .fetch_optional(pool)
            .await?,
    )
}

async fn backlog_status(pool: &SqlitePool) -> Result<String> {
    let settings = super::backlog::settings(pool).await?;
    let items = super::backlog::list(pool, false).await?;
    let blocked = super::backlog::start_block_reason(pool).await?;
    if items.is_empty() {
        let mut msg = crate::locale::text(
            &format!(
                "백로그가 비어 있습니다 (최대 동시 {}, {}).",
                settings.max_open,
                if settings.paused {
                    "일시정지"
                } else {
                    "활성"
                }
            ),
            &format!(
                "Backlog is empty (max open {}, {}).",
                settings.max_open,
                if settings.paused { "paused" } else { "active" }
            ),
        );
        if let Some(reason) = blocked {
            msg.push('\n');
            msg.push_str(&reason);
        }
        return Ok(msg);
    }
    let lines: Vec<String> = items
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            let state = match item.state {
                super::backlog::State::Queued => crate::locale::text("대기 중", "waiting"),
                super::backlog::State::Started => crate::locale::text("진행 중", "running"),
                super::backlog::State::Question => crate::locale::text("확인 필요", "needs answer"),
                super::backlog::State::Done => crate::locale::text("완료", "done"),
                super::backlog::State::Cancelled => crate::locale::text("취소됨", "cancelled"),
            };
            let mut line = format!(
                "{}. [p{}] {} ({})",
                idx + 1,
                item.priority,
                item.title,
                state
            );
            if item.state == super::backlog::State::Question {
                if let Some(reason) = &item.reason {
                    line.push_str(&format!(" - {reason}"));
                }
            }
            line
        })
        .collect();
    let mut out = format!(
        "{}\n{}",
        crate::locale::text(
            &format!(
                "백로그 {}건 (최대 동시 {}, {}):",
                items.len(),
                settings.max_open,
                if settings.paused {
                    "일시정지"
                } else {
                    "활성"
                }
            ),
            &format!(
                "Backlog: {} item(s) (max open {}, {}):",
                items.len(),
                settings.max_open,
                if settings.paused { "paused" } else { "active" }
            ),
        ),
        lines.join("\n")
    );
    if let Some(reason) = blocked {
        out.push('\n');
        out.push_str(&reason);
    }
    Ok(out)
}

async fn rules(pool: &SqlitePool) -> Result<String> {
    let rules = autonomy_rules::list_rules(pool).await?;
    if rules.is_empty() {
        return Ok(crate::locale::text(
            "미리 허락한 규칙이 없습니다. 매번 물어봅니다.",
            "No rules are set. Every such action asks first.",
        ));
    }
    let names: Vec<(String, String)> =
        sqlx::query_as("SELECT project_id, name FROM supervisor_projects")
            .fetch_all(pool)
            .await?;
    Ok(rules
        .iter()
        .map(|rule| {
            let project = names
                .iter()
                .find(|(id, _)| *id == rule.project_id)
                .map_or("*", |(_, name)| name.as_str());
            format!(
                "{project}: {} = {}",
                rule.action.as_str(),
                rule.decision.as_str()
            )
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Sets how later deliveries of a project, or of every project, happen. A delivery already
/// under way keeps the mode it started with.
async fn delivery_mode(
    pool: &SqlitePool,
    mode: Option<Mode>,
    project: Option<String>,
) -> Result<String> {
    let id = match &project {
        None => String::new(),
        Some(name) => match project_id(pool, name).await? {
            Some(id) => id,
            None => {
                return Ok(crate::locale::text(
                    &format!("'{name}' 프로젝트가 없어 전달 방식을 바꾸지 않았습니다."),
                    &format!("There is no project '{name}', so no delivery mode was changed."),
                ))
            }
        },
    };
    match mode {
        Some(mode) => goal_delivery::set_mode(pool, &id, mode).await?,
        None => {
            goal_delivery::remove_mode(pool, &id).await?;
        }
    }
    let how = delivery_report::mode_words(goal_delivery::mode_for(pool, &id).await?);
    let korean = project.as_deref().unwrap_or("모든 프로젝트 기본값");
    let english = project
        .as_deref()
        .unwrap_or("the default for every project");
    Ok(crate::locale::text(
        &format!("전달 방식을 저장했습니다. {korean}: {how}. 앞으로의 전달부터 적용합니다."),
        &format!("Delivery saved for {english}: {how}. It applies to later deliveries."),
    ))
}

/// Sends the instruction of a goal whose start was never confirmed once more.
async fn resend_goal(pool: &SqlitePool, goal_id: &str) -> Result<String> {
    let failed = |error: String| HubError::message(error);
    let goal = super::goal_of(pool, goal_id)
        .await
        .map_err(|error| failed(error.to_string()))?;
    let Some(goal) = goal.filter(|goal| goal.run_state == RunState::DeliveryUncertain) else {
        return Ok(crate::locale::text(
            &format!(
                "작업 {goal_id}은(는) 시작 확인을 기다리는 상태가 아니어서 다시 보내지 않았습니다."
            ),
            &format!(
                "Goal {goal_id} is not waiting on an unconfirmed start, so nothing was sent again."
            ),
        ));
    };
    let owner = super::admission::installation_owner(pool)
        .await
        .map_err(|error| failed(error.to_string()))?;
    super::request::resend_uncertain(pool, &SupervisorRuntime::current(), &goal, &owner)
        .await
        .map_err(|error| failed(error.to_string()))?;
    Ok(crate::locale::text(
        &format!("작업 {goal_id}을(를) 다시 보냅니다."),
        &format!("Sending goal {goal_id} again."),
    ))
}

async fn cancel_goal(pool: &SqlitePool, goal_id: &str) -> Result<String> {
    let failed = |error: String| HubError::message(error);
    let goal = super::goal_of(pool, goal_id)
        .await
        .map_err(|error| failed(error.to_string()))?;
    let Some(goal) = goal.filter(|goal| !goal.run_state.is_terminal()) else {
        return Ok(crate::locale::text(
            &format!("취소할 수 있는 작업 {goal_id}이(가) 없습니다."),
            &format!("There is no open goal {goal_id} to cancel."),
        ));
    };
    let uncertain = goal.run_state == RunState::DeliveryUncertain;
    // Read before the cancel replaces the detail: a run that could not be confirmed stopped at
    // a restart has no worker the cancel can reach.
    let unconfirmed = |goal: &super::SupervisorGoal| {
        goal.state_detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with(RUN_UNCONFIRMED))
    };
    let parts = super::plan_parts::open_parts(pool, goal_id)
        .await
        .map_err(|error| failed(error.to_string()))?;
    let unconfirmed_run = unconfirmed(&goal) || parts.iter().any(unconfirmed);
    let receipt = super::request::cancel_goal(
        pool,
        &SupervisorRuntime::current(),
        &goal,
        goal.revision,
        "cancelled by owner",
        agent_control().as_ref(),
    )
    .await
    .map_err(|error| failed(error.to_string()))?;
    let mut reply = crate::locale::text(
        &format!("작업 {goal_id}을(를) 취소했습니다."),
        &format!("Cancelled goal {goal_id}."),
    );
    // A part that could not be cancelled has a worker nobody asked to stop either.
    let unstopped = |stop: &serde_json::Value| {
        matches!(stop["state"].as_str(), Some("failed" | "not_available"))
    };
    let parts_unstopped = receipt["parts"].as_array().is_some_and(|parts| {
        parts
            .iter()
            .any(|part| part["applied"] == false || unstopped(&part["workerStop"]))
    });
    if unstopped(&receipt) || parts_unstopped || unconfirmed_run {
        reply.push(' ');
        reply.push_str(&crate::locale::text(
            "작업자를 중지하지 못해 아직 실행 중일 수 있으니 직접 중지해 주세요.",
            "Its worker was not stopped and may still be running, so stop it yourself.",
        ));
    }
    if uncertain {
        reply.push(' ');
        reply.push_str(&crate::locale::text(
            "첫 작업자가 시작했다면 그 작업자는 중지되지 않았습니다.",
            "A first worker, if it started, was not stopped.",
        ));
    }
    Ok(reply)
}

async fn run(pool: &SqlitePool, command: Command) -> Result<Option<String>> {
    Ok(Some(match command {
        Command::ResendGoal { goal_id } => resend_goal(pool, &goal_id).await?,
        Command::CancelGoal { goal_id } => cancel_goal(pool, &goal_id).await?,
        Command::Stop => {
            let outcome = stop_work(pool).await?;
            let stopped = outcome.stopped;
            let mut reply = crate::locale::text(
                &format!("모두 멈췄습니다. 실행 {stopped}건을 중지했고, '다시 시작'이라고 할 때까지 새 작업을 시작하지 않습니다."),
                &format!("Everything is stopped. Stopped {stopped} run(s); nothing new starts until you say 'resume'."),
            );
            if !outcome.failed.is_empty() {
                let failed = outcome.failed.join("; ");
                reply.push('\n');
                reply.push_str(&crate::locale::text(
                    &format!("중지하지 못한 것: {failed}"),
                    &format!("Could not stop: {failed}"),
                ));
            }
            let elsewhere = jobs_elsewhere(pool, &crate::cron_pin::current()).await?;
            if !elsewhere.is_empty() {
                let jobs = elsewhere.join(", ");
                reply.push('\n');
                reply.push_str(&crate::locale::text(
                    &format!("다른 컴퓨터의 예약 작업: {jobs}. 지금 연결되지 않는 컴퓨터에서는 다시 연결될 때까지 이 작업이 실행될 수 있습니다."),
                    &format!("Scheduled jobs on your other computers: {jobs}. A computer that cannot be reached now may still run them until it connects again."),
                ));
            }
            reply
        }
        // "resume" without a stop in force is ordinary conversation (or a thread's own command).
        Command::Resume => {
            if !resume(pool).await? {
                return Ok(None);
            }
            // A stopped turn that is still ending is not waited for: it shows the question it gives
            // back itself (`obligations::show_reopened`).
            crate::locale::text(
                "다시 시작합니다. 새 작업을 시작할 수 있습니다.",
                "Resumed. New work can start again.",
            )
        }
        Command::Status => status(pool).await?,
        Command::Rules => rules(pool).await?,
        Command::Backlog => backlog_status(pool).await?,
        Command::PauseBacklog => {
            super::backlog::set_paused(pool, true).await?;
            crate::locale::text(
                "백로그 자동 시작을 일시정지했습니다.",
                "Backlog automatic start is paused.",
            )
        }
        Command::ResumeBacklog => {
            super::backlog::set_paused(pool, false).await?;
            // As the panel's resume does: queued items start now.
            SupervisorRuntime::current().poke_dispatcher();
            crate::locale::text(
                "백로그 자동 시작을 재개했습니다.",
                "Backlog automatic start is resumed.",
            )
        }
        Command::Rule {
            action,
            decision,
            project,
        } => {
            let project_id = match &project {
                None => String::new(),
                Some(name) => match project_id(pool, name).await? {
                    Some(id) => id,
                    None => {
                        return Ok(Some(crate::locale::text(
                            &format!("'{name}' 프로젝트가 없어 규칙을 바꾸지 않았습니다."),
                            &format!("There is no project '{name}', so no rule was changed."),
                        )))
                    }
                },
            };
            match decision {
                Some(decision) => {
                    autonomy_rules::set_rule(pool, &project_id, action, decision).await?
                }
                None => {
                    autonomy_rules::remove_rule(pool, &project_id, action).await?;
                }
            }
            let target = project.as_deref().unwrap_or("*");
            let value = decision.map_or("ask (default)", Decision::as_str);
            let action = action.as_str();
            crate::locale::text(
                &format!("규칙을 저장했습니다: {target}: {action} = {value}"),
                &format!("Rule saved: {target}: {action} = {value}"),
            )
        }
        Command::DeliveryMode { mode, project } => delivery_mode(pool, mode, project).await?,
        Command::RetryDelivery { goal_id } => {
            delivery_report::retry(pool, &SupervisorRuntime::current(), &goal_id)
                .await?
                .unwrap_or_else(|refusal| refusal)
        }
        Command::AnswerDelivery { goal_id, approve } => {
            delivery_report::answer(pool, &SupervisorRuntime::current(), &goal_id, approve)
                .await?
                .unwrap_or_else(|refusal| refusal)
        }
        Command::Limit { scope, max_tokens } => {
            usage_limits::set_limit(pool, scope, max_tokens).await?;
            let scope = scope.as_str();
            let value = max_tokens.map_or_else(|| "off".to_owned(), |max| max.to_string());
            crate::locale::text(
                &format!("사용량 한도를 저장했습니다: {scope} = {value}"),
                &format!("Usage limit saved: {scope} = {value}"),
            )
        }
    }))
}

/// Whether `text` will be answered here, so a channel that takes messages one at a time must not
/// queue it behind a running turn.
pub async fn is_immediate(pool: &SqlitePool, text: &str) -> bool {
    // The run that asked is waiting, so its answer must not wait behind a turn.
    if parse_answer(text).is_some() && QUEUE.get().is_some() {
        return true;
    }
    match parse(text) {
        None => false,
        // An unreadable stop state leaves "resume" to [`handle`], which reports the failure.
        Some(Command::Resume) => {
            is_stopped(pool).await.unwrap_or(true)
                || crate::spend_guard::harness_fenced(pool)
                    .await
                    .unwrap_or(true)
                || crate::spend_guard::any_lane_quota_blocked(pool)
                    .await
                    .unwrap_or(true)
        }
        Some(_) => true,
    }
}

/// Runs `text` when it is one of the owner's commands and returns the reply to post; `None` leaves
/// the message to the normal turn. A command that fails says so instead of reaching a model.
pub async fn handle(pool: &SqlitePool, text: &str) -> Option<String> {
    let failed = |error: String| {
        tracing::warn!(%error, "an owner command failed");
        Some(crate::locale::text(
            &format!("명령을 처리하지 못했습니다: {error}"),
            &format!("The command failed: {error}"),
        ))
    };
    if let (Some((code, reply)), Some(queue)) = (parse_answer(text), QUEUE.get()) {
        return queue
            .answer_by_code(code, reply)
            .await
            .unwrap_or_else(|error| failed(error.to_string()));
    }
    let command = parse(text)?;
    match run(pool, command).await {
        Ok(reply) => reply,
        Err(error) => failed(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_whole_command_message_is_a_command() {
        assert_eq!(parse(" Stop everything! "), Some(Command::Stop));
        assert_eq!(parse("모두 멈춰"), Some(Command::Stop));
        assert_eq!(parse("상태"), Some(Command::Status));
        assert_eq!(parse("stop everything and push"), None);
        assert_eq!(parse("> stop everything"), None);
        assert_eq!(parse("[Forwarded]\nstop everything"), None);
        assert_eq!(parse("allow the user to log in"), None);
        assert_eq!(
            parse("allow push for my app"),
            Some(Command::Rule {
                action: Action::PushBranch,
                decision: Some(Decision::Allow),
                project: Some("my app".to_owned()),
            })
        );
        assert_eq!(
            parse("forget merge"),
            Some(Command::Rule {
                action: Action::Merge,
                decision: None,
                project: None,
            })
        );
        assert_eq!(
            parse("limit day off"),
            Some(Command::Limit {
                scope: Scope::Day,
                max_tokens: None
            })
        );
        assert_eq!(parse("limit day -1"), None);
    }

    #[test]
    fn delivery_commands_are_whole_messages_in_both_languages() {
        let id = "0f8fad5b-d9cb-469f-a165-70867728950e";
        for (text, mode, project) in [
            ("deliver local", Some(Mode::Local), None),
            (
                "Deliver push for my app.",
                Some(Mode::LocalPush),
                Some("my app"),
            ),
            ("deliver pr for ferryx", Some(Mode::Pr), Some("ferryx")),
            ("deliver default", None, None),
            ("전달 로컬", Some(Mode::Local), None),
            (
                "전달 푸시 프로젝트 ferryx",
                Some(Mode::LocalPush),
                Some("ferryx"),
            ),
            ("전달 pr", Some(Mode::Pr), None),
            ("전달 기본 프로젝트 ferryx", None, Some("ferryx")),
        ] {
            let project = project.map(str::to_owned);
            assert_eq!(
                parse(text),
                Some(Command::DeliveryMode { mode, project }),
                "{text}"
            );
        }
        for (text, approve) in [("deliver yes", true), ("전달 거절", false)] {
            assert_eq!(
                parse(&format!("{text} {id}")),
                Some(Command::AnswerDelivery {
                    goal_id: id.to_owned(),
                    approve,
                })
            );
        }
        for text in ["retry delivery", "전달 재시도"] {
            assert_eq!(
                parse(&format!("{text} {id}")),
                Some(Command::RetryDelivery {
                    goal_id: id.to_owned()
                })
            );
        }
        for text in [
            "deliver yes please",
            "deliver pr and tell me",
            "please deliver local",
            "retry delivery of the package",
            "전달 pr 해 줘",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }

    #[tokio::test]
    async fn a_delivery_mode_changes_one_project_and_an_unknown_one_changes_nothing() {
        let pool = crate::storage::memory().await.unwrap();
        let identity = crate::supervisor::ensure_identity(&pool, "owner")
            .await
            .unwrap();
        let mut ids = Vec::new();
        for name in ["ferryx", "site"] {
            let project = crate::supervisor::create_project(
                &pool,
                &identity.supervisor_id,
                name,
                &format!("github.com/example/{name}"),
            )
            .await
            .unwrap();
            ids.push(project.project_id);
        }
        assert!(handle(&pool, "deliver pr for ferryx").await.is_some());
        assert_eq!(
            goal_delivery::mode_for(&pool, &ids[0]).await.unwrap(),
            Mode::Pr
        );
        assert_eq!(
            goal_delivery::mode_for(&pool, &ids[1]).await.unwrap(),
            Mode::Local
        );
        let refused = handle(&pool, "deliver push for nowhere").await.unwrap();
        assert!(refused.contains("nowhere"), "{refused}");
        assert_eq!(goal_delivery::list_modes(&pool).await.unwrap().len(), 1);
        assert!(handle(&pool, "deliver default for ferryx").await.is_some());
        assert!(goal_delivery::list_modes(&pool).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn only_enabled_jobs_of_another_computer_may_go_on_elsewhere() {
        let pool = crate::storage::memory().await.unwrap();
        for (id, machine, enabled) in [
            ("away", Some("m-b"), 1),
            ("away-off", Some("m-b"), 0),
            ("here", Some("m-a"), 1),
            ("unpinned", None, 1),
        ] {
            sqlx::query(
                "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, machine_id)
                 VALUES(?, 'every 10m', '{}', ?, ?)",
            )
            .bind(id)
            .bind(enabled)
            .bind(machine)
            .execute(&pool)
            .await
            .unwrap();
        }
        let elsewhere = async |machine| {
            let here = crate::cron_pin::Pinning::of(machine);
            jobs_elsewhere(&pool, &here).await.unwrap()
        };
        assert_eq!(elsewhere(Some("m-a")).await, ["away"]);
        assert!(elsewhere(None).await.is_empty());
    }

    /// The standby reads the holder's decision and hands it its own, as over the link. Both end
    /// with the same one, and a second exchange changes nothing. Returns whether they are stopped.
    async fn exchange(standby: &SqlitePool, holder: &SqlitePool) -> bool {
        for repeated in [false, true] {
            let holders = stop_state(holder).await.unwrap();
            let news = take_holder_stop(standby, &holders).await.unwrap();
            assert!(!repeated || news.is_none(), "{news:?}");
            if let Some(news) = news {
                take_standby_stop(holder, &news).await.unwrap();
            }
        }
        let last = stop_state(holder).await.unwrap();
        assert_eq!(stop_state(standby).await.unwrap(), last);
        for pool in [standby, holder] {
            assert_eq!(is_stopped(pool).await.unwrap(), last.stopped());
        }
        last.stopped()
    }

    /// The lines the computers have for the owner.
    async fn told<const N: usize>(pools: [&SqlitePool; N]) -> usize {
        let mut lines = 0;
        for pool in pools {
            let waiting = crate::spend_guard::waiting_notices(pool).await.unwrap();
            lines += waiting.len();
        }
        lines
    }

    /// The holder is stopped while it is offline, and another computer takes the bot over without
    /// having heard: the stop stays, and reaches the new holder when the first one is back.
    #[tokio::test]
    async fn a_stop_said_on_an_offline_holder_reaches_the_holder_after_it() {
        let former = crate::storage::memory().await.unwrap();
        let holder = crate::storage::memory().await.unwrap();
        stop_all(&former).await.unwrap();
        assert!(exchange(&former, &holder).await);
        assert_eq!(told([&former, &holder]).await, 0);
    }

    /// "stop everything", then "resume" said to one computer while it is out of reach, and "stop
    /// everything" to another one: they stay stopped whichever of the two holds the bot and
    /// whatever the times of the stops say, the owner is told once, and his "resume" then counts.
    #[tokio::test]
    async fn a_stop_wins_over_a_resume_said_out_of_reach_of_it() {
        for stopped_at in ["2026-01-01T00:00:00+00:00", "2036-01-01T00:00:00+00:00"] {
            for resumed_holds in [true, false] {
                let resumed = crate::storage::memory().await.unwrap();
                let stopped = crate::storage::memory().await.unwrap();
                stop_all(&resumed).await.unwrap();
                assert!(resume(&resumed).await.unwrap());
                stop_all(&stopped).await.unwrap();
                sqlx::query("UPDATE supervisor_stop SET stopped_at = ?")
                    .bind(stopped_at)
                    .execute(&stopped)
                    .await
                    .unwrap();
                let (standby, holder) = if resumed_holds {
                    (&stopped, &resumed)
                } else {
                    (&resumed, &stopped)
                };
                assert!(exchange(standby, holder).await);
                assert_eq!(told([standby, holder]).await, 1);
                assert!(resume(holder).await.unwrap());
                assert!(!exchange(standby, holder).await);
                assert_eq!(told([standby, holder]).await, 0, "the line is taken back");
            }
        }
    }

    /// "resume" on a new holder that knew the stop is the owner's last word for the computer the
    /// stop was said to, and the old stop offered late changes nothing.
    #[tokio::test]
    async fn a_resume_after_a_take_over_wins_over_the_stop_it_knew() {
        let former = crate::storage::memory().await.unwrap();
        let holder = crate::storage::memory().await.unwrap();
        stop_all(&former).await.unwrap();
        let stop = stop_state(&former).await.unwrap();
        take_standby_stop(&holder, &stop).await.unwrap();
        assert!(resume(&holder).await.unwrap());
        assert!(!exchange(&former, &holder).await);
        take_standby_stop(&holder, &stop).await.unwrap();
        assert!(!is_stopped(&holder).await.unwrap());
        assert_eq!(told([&former, &holder]).await, 0);
    }

    /// A computer that was off while the owner stopped and resumed another one for years does not
    /// bring back the stop it still has.
    #[tokio::test]
    async fn a_stop_lifted_long_ago_stays_lifted_on_a_computer_that_was_off() {
        for holder_was_off in [true, false] {
            let off = crate::storage::memory().await.unwrap();
            let on = crate::storage::memory().await.unwrap();
            let mut conn = on.acquire().await.unwrap();
            owner_decision::say(&mut conn, true).await.unwrap();
            drop(conn);
            assert!(exchange(&off, &on).await);
            let mut conn = on.acquire().await.unwrap();
            for _ in 0..1000 {
                assert!(owner_decision::say(&mut conn, false).await.unwrap());
                assert!(owner_decision::say(&mut conn, true).await.unwrap());
            }
            assert!(owner_decision::say(&mut conn, false).await.unwrap());
            drop(conn);
            let (standby, holder) = if holder_was_off {
                (&on, &off)
            } else {
                (&off, &on)
            };
            assert!(!exchange(standby, holder).await);
            assert_eq!(told([&off, &on]).await, 0);
            assert_eq!(stop_state(&off).await.unwrap().known.len(), 1);
        }
    }

    /// A harness fenced on either computer starts again there after a "resume" said to either of
    /// them, once the one it was said to had heard of the fence.
    #[tokio::test]
    async fn a_resume_said_to_either_computer_lifts_the_fence_of_the_other() {
        use crate::spend_guard::{fence_overage, hold};
        for holder_fenced in [true, false] {
            for said_to_holder in [true, false] {
                let holder = crate::storage::memory().await.unwrap();
                let standby = crate::storage::memory().await.unwrap();
                let fenced = if holder_fenced { &holder } else { &standby };
                assert!(fence_overage(fenced, "harness:omo", "overage", 1)
                    .await
                    .unwrap());
                assert!(!exchange(&standby, &holder).await);
                assert!(hold(fenced, "omo", None).await.unwrap().is_some());
                let said_to = if said_to_holder { &holder } else { &standby };
                assert!(resume(said_to).await.unwrap());
                assert!(!exchange(&standby, &holder).await);
                assert_eq!(hold(fenced, "omo", None).await.unwrap(), None);
                assert_eq!(told([&holder, &standby]).await, 0, "the line is taken back");
            }
        }
    }

    /// The quota block of a lane ends with a "resume" said to either computer, wherever it stands.
    /// Nothing else the two tell each other lifts it.
    #[tokio::test]
    async fn a_resume_said_to_either_computer_lifts_the_quota_block_of_a_lane() {
        use crate::spend_guard::{lane_quota_blocked, mark_quota_blocked};
        for holder_blocked in [true, false] {
            for said_to_holder in [true, false] {
                let holder = crate::storage::memory().await.unwrap();
                let standby = crate::storage::memory().await.unwrap();
                let blocked = if holder_blocked { &holder } else { &standby };
                crate::lanes::state::insert_lane(blocked, "l", "l", "lead", "/tmp", "done")
                    .await
                    .unwrap();
                mark_quota_blocked(blocked, "l", "429", 1).await.unwrap();
                assert!(is_immediate(blocked, "resume").await);
                assert!(!exchange(&standby, &holder).await);
                assert!(lane_quota_blocked(blocked, "l").await);
                let said_to = if said_to_holder { &holder } else { &standby };
                let here = said_to_holder == holder_blocked;
                assert_eq!(resume(said_to).await.unwrap(), here);
                assert!(!exchange(&standby, &holder).await);
                assert!(!lane_quota_blocked(blocked, "l").await);
                assert!(!is_immediate(blocked, "resume").await);
            }
        }
    }

    /// "stop everything" said to two computers out of reach of each other, and a "resume" that knew
    /// one of the two: whichever meets the third first, it stays stopped and the owner is told once.
    #[tokio::test]
    async fn a_resume_that_knew_one_of_two_stops_does_not_lift_the_other() {
        for resume_first in [true, false] {
            let holder = crate::storage::memory().await.unwrap();
            let resumed = crate::storage::memory().await.unwrap();
            let asleep = crate::storage::memory().await.unwrap();
            stop_all(&resumed).await.unwrap();
            assert!(exchange(&asleep, &resumed).await);
            assert!(resume(&resumed).await.unwrap());
            stop_all(&holder).await.unwrap();
            let order = if resume_first {
                [&resumed, &asleep, &resumed]
            } else {
                [&asleep, &resumed, &asleep]
            };
            for standby in order {
                assert!(exchange(standby, &holder).await);
            }
            assert_eq!(told([&holder, &resumed, &asleep]).await, 1);
            assert!(resume(&holder).await.unwrap());
            for standby in order {
                assert!(!exchange(standby, &holder).await);
            }
            assert_eq!(told([&holder, &resumed, &asleep]).await, 0);
        }
    }

    #[tokio::test]
    async fn stop_blocks_starts_and_stops_running_runs_until_resume() {
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&pool)
            .await
            .unwrap();
        for (run, state) in [("r1", "running"), ("r2", "queued")] {
            sqlx::query(
                "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, state, created_at)
                 VALUES(?, ?, 1, 'h', ?, 'now')",
            )
            .bind(run)
            .bind(run)
            .bind(state)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json)
             VALUES('job', 'every 10m', '{}', 1, '2020-01-01T00:00:00Z', '[]')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let turn = crate::chat::turns::begin("turn-under-way", "C1");
        let cancelled = turn.stop();
        let mut asked = turn.stop();
        let ending = tokio::spawn(async move {
            let heard = asked.wait_for(|stop| *stop).await.is_ok();
            drop(turn);
            heard
        });
        assert!(handle(&pool, "resume").await.is_none());
        assert!(handle(&pool, "stop everything").await.is_some());
        assert!(is_stopped(&pool).await.unwrap());
        assert!(stopped_notice(&pool).await.is_some());
        assert!(usage_limits::may_start(&pool, "r2")
            .await
            .unwrap()
            .is_some());
        assert!(*cancelled.borrow());
        assert!(ending.is_finished(), "the reply waits for the turn");
        assert!(ending.await.unwrap());
        assert!(crate::control::is_paused(&pool).await.unwrap());
        let now = chrono::Utc::now();
        assert!(crate::schedule::claim_due(&pool, now, 1)
            .await
            .unwrap()
            .is_empty());
        assert!(!crate::schedule::next_wait(&pool, now)
            .await
            .unwrap()
            .is_zero());
        let states: Vec<String> =
            sqlx::query_scalar("SELECT state FROM supervisor_goal_runs ORDER BY run_id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(states, ["stopped", "queued"]);
        assert!(handle(&pool, "resume").await.is_some());
        assert!(!is_stopped(&pool).await.unwrap());
        assert!(stopped_notice(&pool).await.is_none());
        assert_eq!(usage_limits::may_start(&pool, "r2").await.unwrap(), None);
        assert!(!crate::control::is_paused(&pool).await.unwrap());
        assert_eq!(
            crate::schedule::claim_due(&pool, chrono::Utc::now(), 1)
                .await
                .unwrap()
                .len(),
            1
        );
    }
}
