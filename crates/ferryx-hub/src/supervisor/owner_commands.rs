//! The owner's direct commands: stop everything, resume, status, autonomy rules and usage limits.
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
use super::orchestration::AgentHost;
use super::owner_decision::{self, OwnerDecision};
use super::questions;
use super::run_queue::RunQueue;
use super::usage_limits::{self, Scope};
use crate::agent_control::{AgentControl, AgentOp, LOCAL_HOST_ID};
use crate::error::Result;
use crate::running_bot::BotSlot;
use crate::storage::{now_rfc3339, WriteTx};

static HOST: BotSlot<Arc<dyn AgentHost>> = BotSlot::new();
static CONTROL: BotSlot<Arc<dyn AgentControl>> = BotSlot::new();
static QUEUE: BotSlot<RunQueue> = BotSlot::new();

/// `hub_meta`: when the stop that the last "resume" lifted was said, for the questions the reply to
/// that "resume" shows ([`questions::shown_to`]).
pub(super) const STOP_LIFTED_KEY: &str = "owner_stop_lifted";

/// Raised after each decision of the owner to stop or resume, of whichever hub in this process.
static STOP_CHANGES: LazyLock<watch::Sender<()>> = LazyLock::new(|| watch::channel(()).0);

/// Hears each change of the stop. Subscribe before reading [`is_stopped`], so a stop said after
/// the read is not missed.
pub fn stop_changes() -> watch::Receiver<()> {
    STOP_CHANGES.subscribe()
}

/// Tells everything that listens on [`stop_changes`] to read the stop again.
pub(crate) fn announce_stop_change() {
    STOP_CHANGES.send_replace(());
}

/// How long a stop waits for the turns it ended to be settled before it answers.
const SETTLE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
/// How long a "resume" waits for the turns a stop ended: a harness that does not end on the
/// interrupt is killed within this time.
const RESUME_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

#[cfg(test)]
tokio::task_local! {
    /// How long the stops and resumes of a test wait for the turns they end.
    pub(crate) static SETTLE_WITHIN: std::time::Duration;
}

/// Waits until `turns` are settled, at most `within`; how many are not.
async fn settled(turns: Vec<watch::Receiver<bool>>, within: std::time::Duration) -> usize {
    #[cfg(test)]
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

/// Gives `answer <code> ...` the queue whose runs ask.
pub fn install_run_queue(queue: RunQueue) {
    QUEUE.set(queue);
}

/// The queue [`install_run_queue`] gave the bot running now.
pub(crate) fn run_queue() -> Option<RunQueue> {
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
        _ => {}
    }
    let words: Vec<&str> = line.split_whitespace().collect();
    match words.as_slice() {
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

/// Whether the hub's own answer to `text` may come between a question and the owner's answer to it:
/// he stops or resumes everything, or a stop is in force and his answer has to wait for "resume".
pub(crate) async fn hides_question(pool: &SqlitePool, text: &str) -> bool {
    matches!(parse(text), Some(Command::Stop | Command::Resume))
        || is_stopped(pool).await.unwrap_or(false)
}

/// `said`, the hub's own answer to `actor`'s message, with the open question the message was sent
/// under when `said` would hide it ([`hides_question`]): the number the owner sends after "resume"
/// still answers it.
pub(crate) async fn with_question(
    pool: &SqlitePool,
    actor: &ActorContext,
    conversation: &questions::Conversation,
    reference: Option<&questions::Reference>,
    said: String,
) -> String {
    if !hides_question(pool, &actor.source_body).await {
        return said;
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

/// Blocks every new start until [`resume`], then stops all live runs.
pub async fn stop_all(pool: &SqlitePool) -> Result<Stopped> {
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
    let unsettled = settled(turns, SETTLE_WAIT).await;
    if unsettled > 0 {
        outcome
            .failed
            .push(format!("{unsettled} turn(s) are still ending"));
    }
    Ok(outcome)
}

/// Lifts a stop and every harness fence; returns whether there was either. It is recorded without
/// a stop too: another computer may still hold an older one this hub never heard of.
pub async fn resume(pool: &SqlitePool) -> Result<bool> {
    let fenced = crate::spend_guard::release_harness_fences(pool).await?;
    let mut tx = pool.begin_write().await?;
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
    Ok(stopped || fenced)
}

/// The owner's last decision, as a standby asks this holder for it.
pub async fn stop_state(pool: &SqlitePool) -> Result<OwnerDecision> {
    let mut conn = pool.acquire().await?;
    owner_decision::read(&mut conn, "main").await
}

/// Takes the decision the holder answered to this standby ([`stop_state`]) unless the owner's last
/// one is known here. Returns that one when the holder has yet to hear it.
pub async fn take_holder_stop(
    pool: &SqlitePool,
    holders: OwnerDecision,
) -> Result<Option<OwnerDecision>> {
    let mut tx = pool.begin_write().await?;
    let merged = owner_decision::merge(&mut tx, holders, true).await?;
    tx.commit().await?;
    if merged.changed {
        announce_stop_change();
    }
    if merged.moved {
        crate::schedule::poke_scheduler();
    }
    let kept = merged.decision;
    Ok((kept.counted && kept.supersedes(&holders)).then_some(kept))
}

/// Takes, on the holder, the decision a standby was told while it held the bot itself or that it
/// has from an earlier holder ([`take_holder_stop`]). A newer stop ends what runs here.
pub async fn take_standby_stop(pool: &SqlitePool, standbys: OwnerDecision) -> Result<()> {
    let mut tx = pool.begin_write().await?;
    let merged = owner_decision::merge(&mut tx, standbys, false).await?;
    tx.commit().await?;
    if merged.changed {
        announce_stop_change();
    }
    if !merged.moved {
        return Ok(());
    }
    if !merged.decision.stopped {
        crate::schedule::poke_scheduler();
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

async fn run(pool: &SqlitePool, command: Command) -> Result<Option<String>> {
    Ok(Some(match command {
        Command::Stop => {
            let outcome = stop_all(pool).await?;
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
            // As after a stop: the question such a turn was answering is the owner's again once it
            // is settled. One that takes longer shows it itself (`obligations::show_reopened`).
            let ending = crate::chat::turns::stopping(crate::chat::turns::current_key().as_deref());
            let unsettled = settled(ending, RESUME_WAIT).await;
            let mut reply = crate::locale::text(
                "다시 시작합니다. 새 작업을 시작할 수 있습니다.",
                "Resumed. New work can start again.",
            );
            if unsettled > 0 {
                reply.push('\n');
                reply.push_str(&crate::locale::text(
                    &format!("아직 끝나지 않은 이전 답변: {unsettled}건"),
                    &format!("{unsettled} stopped turn(s) are still ending."),
                ));
            }
            reply
        }
        Command::Status => status(pool).await?,
        Command::Rules => rules(pool).await?,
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

    const MINUTE_MS: i64 = 60_000;

    fn stop_said(minutes_ago: i64) -> OwnerDecision {
        OwnerDecision {
            said_at_ms: Utc::now().timestamp_millis() - minutes_ago * MINUTE_MS,
            stopped: true,
            counted: true,
        }
    }

    /// The holder is stopped while it is offline, and another computer takes the bot over without
    /// having heard: the stop stays, and reaches the new holder when the first one is back.
    #[tokio::test]
    async fn a_stop_said_on_an_offline_holder_reaches_the_holder_after_it() {
        let former = crate::storage::memory().await.unwrap();
        let holder = crate::storage::memory().await.unwrap();
        stop_all(&former).await.unwrap();
        let unheard = stop_state(&holder).await.unwrap();
        let newer = take_holder_stop(&former, unheard).await.unwrap();
        assert!(is_stopped(&former).await.unwrap());
        take_standby_stop(&holder, newer.expect("the holder has yet to hear it"))
            .await
            .unwrap();
        assert!(is_stopped(&holder).await.unwrap());
        let heard = stop_state(&holder).await.unwrap();
        assert_eq!(take_holder_stop(&former, heard).await.unwrap(), None);
        assert!(is_stopped(&former).await.unwrap());
    }

    /// "resume" on a new holder that never heard of the stop is the owner's last word for the
    /// computer that did.
    #[tokio::test]
    async fn a_resume_after_a_take_over_wins_over_the_older_stop() {
        let former = crate::storage::memory().await.unwrap();
        let holder = crate::storage::memory().await.unwrap();
        take_standby_stop(&former, stop_said(1)).await.unwrap();
        assert!(is_stopped(&former).await.unwrap());
        assert!(!resume(&holder).await.unwrap(), "nothing was stopped there");
        let resumed = stop_state(&holder).await.unwrap();
        assert_eq!(take_holder_stop(&former, resumed).await.unwrap(), None);
        assert!(!is_stopped(&former).await.unwrap());
        // Offered late, the old stop changes nothing.
        take_standby_stop(&holder, stop_said(1)).await.unwrap();
        assert!(!is_stopped(&holder).await.unwrap());
    }

    /// Several decisions said on the holder while it was offline lose to one later decision on the
    /// holder after it, whichever that is.
    #[tokio::test]
    async fn a_later_decision_wins_over_several_earlier_ones_said_offline() {
        for stops in [true, false] {
            let former = crate::storage::memory().await.unwrap();
            let holder = crate::storage::memory().await.unwrap();
            stop_all(&former).await.unwrap();
            resume(&former).await.unwrap();
            if !stops {
                stop_all(&former).await.unwrap();
            }
            let later = OwnerDecision {
                stopped: stops,
                ..stop_said(-1)
            };
            take_standby_stop(&holder, later).await.unwrap();
            let heard = stop_state(&holder).await.unwrap();
            assert_eq!(heard, later);
            assert_eq!(take_holder_stop(&former, heard).await.unwrap(), None);
            for pool in [&former, &holder] {
                assert_eq!(is_stopped(pool).await.unwrap(), stops);
            }
        }
    }

    /// The clock of the computer that was stopped is an hour ahead.
    #[tokio::test]
    async fn a_resume_wins_over_a_stop_from_a_fast_clock() {
        let holder = crate::storage::memory().await.unwrap();
        let standby = crate::storage::memory().await.unwrap();
        let ahead = stop_said(-60);
        for pool in [&holder, &standby] {
            assert_eq!(take_holder_stop(pool, ahead).await.unwrap(), None);
            assert!(is_stopped(pool).await.unwrap());
        }
        assert!(resume(&holder).await.unwrap());
        let resumed = stop_state(&holder).await.unwrap();
        assert_eq!(take_holder_stop(&standby, resumed).await.unwrap(), None);
        assert!(!is_stopped(&standby).await.unwrap());
    }

    /// "resume" is answered after the turns that a stop ended are settled.
    #[tokio::test]
    async fn a_resume_waits_for_the_turns_still_ending() {
        let pool = crate::storage::memory().await.unwrap();
        let turn = crate::chat::turns::begin("turn-ending", "C1");
        let stop = SETTLE_WITHIN.scope(std::time::Duration::ZERO, handle(&pool, "stop everything"));
        assert!(stop.await.is_some());
        let mut changes = stop_changes();
        let settled = std::cell::Cell::new(false);
        let resume = async {
            assert!(handle(&pool, "resume").await.is_some());
            assert!(settled.get(), "the reply waits for the turn");
        };
        tokio::join!(resume, async {
            // Another test's stop may wake this too.
            while is_stopped(&pool).await.unwrap() {
                changes.changed().await.unwrap();
            }
            settled.set(true);
            drop(turn);
        });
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
