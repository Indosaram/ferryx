//! The secretary's one daemon timer. It sleeps until the next due job, the next brief or the
//! next owner-activity check, and wakes early when a job is stored or the settings change.
//! Nothing here calls a model, except the optional brief phrasing.
//!
//! Every occurrence is claimed once ([`super::store::claim_in`]); a job's row only moves on
//! after its occurrence was claimed, so a restart between the two finds the claim and moves the
//! row without saying anything twice. An occurrence handled [`super::LATE_SKIP`] or more after
//! it was due is not run: the owner gets a note that it was skipped instead.
//!
//! With a [`super::ProjectBrief`] installed, the morning brief ends with the Projects section and
//! each of the project assistant's extra brief times (`assistant.extraBriefTimes` of the
//! supervisor settings) is a window, occurrence `brief-projects-HHMM`, that sends the section
//! alone and nothing when there is none. A brief asks for its section once
//! ([`project_section`]); its held items are marked delivered only after the send succeeded.
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, NaiveTime, TimeDelta, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::SqlitePool;

use super::brief::{self, BriefKind};
use super::deliver::{self, Delivery, Target};
use super::store::{self, Advance, JobRow};
use super::tools::{self, stamp, unstamp, JobAction, JobKind, WatchCondition};
use super::watch::{self, Verdict};
use super::{BriefTarget, Deps, ProjectBriefKind, ProjectSection, Settings, LATE_SKIP};
use crate::error::{HubError, Result};
use crate::supervisor::admission::{self, ActorContext, OwnerChoices, SubmitOutcome};
use crate::supervisor::ChannelProvider;

/// Longest sleep between two looks: owner activity (the away digest) and clock jumps are
/// noticed within it.
pub const MAX_SLEEP: Duration = Duration::from_secs(60);
/// `secretary_state` key of the owner's last activity the timer saw.
pub const OWNER_SEEN_KEY: &str = "owner_seen";
/// Occurrence job ids of the brief and the away digest, per target.
pub const MORNING_JOB: &str = "brief-morning";
pub const AWAY_JOB: &str = "brief-away";
/// Occurrence job id prefix of an extra project brief window: `brief-projects-HHMM`.
pub const PROJECTS_JOB: &str = "brief-projects";
/// `secretary_state` key prefix of the Projects section a brief occurrence was given
/// ([`project_section`]), per brief job.
pub const PROJECTS_ASKED_PREFIX: &str = "projects-asked:";

/// Runs the timer with the wall clock until the task is aborted. `home_session` is the owner's
/// home conversation (the brief's home target).
pub async fn serve(
    pool: SqlitePool,
    runtime: Arc<crate::supervisor::SupervisorRuntime>,
    home_session: Option<String>,
) {
    loop {
        let now = Utc::now();
        let settings = super::settings(&pool).await;
        let tz = super::owner_timezone();
        if settings.enabled {
            let deps = super::installed();
            if let Err(error) = tick(
                &pool,
                &runtime,
                home_session.as_deref(),
                &settings,
                &deps,
                now,
                tz,
            )
            .await
            {
                tracing::warn!(%error, "secretary timer pass failed");
            }
        }
        let wake_at = next_wake(&pool, &settings, Utc::now(), tz).await;
        let sleep = (wake_at - Utc::now())
            .to_std()
            .unwrap_or(Duration::ZERO)
            .min(MAX_SLEEP);
        tokio::select! {
            _ = tokio::time::sleep(sleep) => {}
            _ = super::wake().notified() => {}
        }
    }
}

/// When the timer next has something to do: the earliest live job, the next brief, or the next
/// extra project brief window.
pub async fn next_wake(
    pool: &SqlitePool,
    settings: &Settings,
    now: DateTime<Utc>,
    tz: Tz,
) -> DateTime<Utc> {
    let ceiling = now + TimeDelta::from_std(MAX_SLEEP).unwrap_or(TimeDelta::minutes(1));
    if !settings.enabled {
        return ceiling;
    }
    let mut wake = ceiling;
    match store::next_due(pool).await {
        Ok(Some(due)) => wake = wake.min(due),
        Ok(None) => {}
        Err(error) => tracing::warn!(%error, "secretary next due job was not read"),
    }
    if settings.brief_enabled {
        wake = wake.min(next_local(now, settings.brief_time(), tz));
    }
    for time in extra_brief_times(pool).await {
        wake = wake.min(next_local(now, time, tz));
    }
    wake
}

/// The first `time` (local in `tz`) after `now`: today's, or tomorrow's once today's passed.
fn next_local(now: DateTime<Utc>, time: NaiveTime, tz: Tz) -> DateTime<Utc> {
    let today = local_due(now, time, tz);
    if today > now {
        today
    } else {
        local_due(now + TimeDelta::days(1), time, tz)
    }
}

/// Today's (in `tz`, at `now`) morning brief time.
pub fn morning_due(now: DateTime<Utc>, settings: &Settings, tz: Tz) -> DateTime<Utc> {
    local_due(now, settings.brief_time(), tz)
}

/// `time` on today's date in `tz`, at `now`.
fn local_due(now: DateTime<Utc>, time: NaiveTime, tz: Tz) -> DateTime<Utc> {
    let date = now.with_timezone(&tz).date_naive();
    tz.from_local_datetime(&date.and_time(time))
        .earliest()
        .map(|at| at.with_timezone(&Utc))
        .unwrap_or(now)
}

/// One pass: every due job, the morning brief, the extra project brief windows, the away
/// digest.
pub async fn tick(
    pool: &SqlitePool,
    rt: &crate::supervisor::SupervisorRuntime,
    home_session: Option<&str>,
    settings: &Settings,
    deps: &Deps,
    now: DateTime<Utc>,
    tz: Tz,
) -> Result<()> {
    for job in store::due(pool, now).await? {
        if let Err(error) = run_job(pool, rt, &job, deps, now, tz).await {
            tracing::warn!(%error, job = %job.job_id, "secretary job pass failed");
        }
    }
    if settings.brief_enabled {
        morning(pool, home_session, settings, deps, now, tz).await?;
    }
    if let Err(error) = project_windows(pool, home_session, settings, deps, now, tz).await {
        tracing::warn!(%error, "secretary project brief windows pass failed");
    }
    if settings.away_enabled {
        away(pool, home_session, settings, deps, now, tz).await?;
    }
    Ok(())
}

fn say(ko: &str, en: &str) -> String {
    crate::locale::text(ko, en)
}

fn hhmm(at: DateTime<Utc>, tz: Tz) -> String {
    at.with_timezone(&tz).format("%H:%M").to_string()
}

async fn send(
    pool: &SqlitePool,
    job: &JobRow,
    due_at: &str,
    outcome: &str,
    note: Option<&str>,
    text: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    let target = deliver::target_of(pool, &job.origin()).await?;
    deliver::deliver(
        pool,
        &target,
        &Delivery {
            job_id: &job.job_id,
            due_at,
            outcome,
            note,
            text,
        },
        now,
    )
    .await
}

fn moved(state: &str, next_at: Option<DateTime<Utc>>, job: &JobRow) -> Advance {
    Advance {
        state: state.into(),
        next_at,
        fired: false,
        note: None,
        watch_state: job.watch_state.clone(),
        errors: job.consecutive_errors,
    }
}

async fn run_job(
    pool: &SqlitePool,
    rt: &crate::supervisor::SupervisorRuntime,
    job: &JobRow,
    deps: &Deps,
    now: DateTime<Utc>,
    tz: Tz,
) -> Result<()> {
    let Some(due) = job.next_at() else {
        return Ok(());
    };
    let due_at = stamp(due);
    let late = now - due >= LATE_SKIP;
    let spec = job.spec();
    match job.kind() {
        None => {
            store::advance(pool, job, &moved("failed", None, job), now).await?;
        }
        Some(JobKind::Remind) => {
            let text = spec
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or(&job.title);
            let (outcome, message) = if late {
                (
                    "skipped_late",
                    say(
                        &format!("늦게 확인한 리마인더 ({} 예정): {text}", hhmm(due, tz)),
                        &format!("Late reminder (was due {}): {text}", hhmm(due, tz)),
                    ),
                )
            } else {
                (
                    "delivered",
                    say(&format!("리마인더: {text}"), &format!("Reminder: {text}")),
                )
            };
            send(pool, job, &due_at, outcome, None, &message, now).await?;
            let mut done = moved("done", None, job);
            done.fired = true;
            store::advance(pool, job, &done, now).await?;
        }
        Some(JobKind::Schedule) => run_schedule(pool, rt, job, &spec, due, late, now, tz).await?,
        Some(JobKind::Watch) => run_watch(pool, job, &spec, &due_at, deps, now).await?,
        Some(JobKind::CalendarProposal) => {
            let message = say(
                &format!(
                    "캘린더 제안 \u{201c}{}\u{201d} ({})이 승인 없이 만료됐어요. 캘린더에는 아무것도 쓰지 않았어요.",
                    job.title, job.job_id
                ),
                &format!(
                    "Calendar proposal \u{201c}{}\u{201d} ({}) expired without your approval; nothing was written.",
                    job.title, job.job_id
                ),
            );
            send(pool, job, &due_at, "expired", None, &message, now).await?;
            store::advance(pool, job, &moved("expired", None, job), now).await?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_schedule(
    pool: &SqlitePool,
    rt: &crate::supervisor::SupervisorRuntime,
    job: &JobRow,
    spec: &Value,
    due: DateTime<Utc>,
    late: bool,
    now: DateTime<Utc>,
    tz: Tz,
) -> Result<()> {
    let due_at = stamp(due);
    let cron = spec.get("cron").and_then(Value::as_str).unwrap_or_default();
    let zone = spec
        .get("timezone")
        .and_then(Value::as_str)
        .and_then(|name| name.parse::<Tz>().ok())
        .unwrap_or(tz);
    let action: Option<JobAction> = spec
        .get("action")
        .cloned()
        .and_then(|action| serde_json::from_value(action).ok());
    // The next run is after now, never a backlog: occurrences missed while the hub was down are
    // not replayed one by one.
    let next = tools::cron_next(cron, zone, now.max(due)).ok();
    if late {
        let message = say(
            &format!(
                "예약 작업 \u{201c}{}\u{201d}의 {} 실행을 늦게 확인해서 건너뛰었어요.",
                job.title,
                hhmm(due, zone)
            ),
            &format!(
                "Skipped a late run of \u{201c}{}\u{201d} (was due {}).",
                job.title,
                hhmm(due, zone)
            ),
        );
        send(pool, job, &due_at, "skipped_late", None, &message, now).await?;
    } else {
        match action {
            Some(JobAction::Post { text }) => {
                let message = format!("[{}] {text}", job.title);
                send(pool, job, &due_at, "delivered", None, &message, now).await?;
            }
            Some(JobAction::Goal {
                title,
                requirements,
                project,
            }) => {
                admit_goal(
                    pool,
                    rt,
                    job,
                    &due_at,
                    &title,
                    &requirements,
                    project.as_deref(),
                    now,
                )
                .await?
            }
            None => {
                store::advance(pool, job, &moved("failed", None, job), now).await?;
                return Ok(());
            }
        }
    }
    let mut advanced = match next {
        Some(next) => moved("active", Some(next), job),
        None => moved("failed", None, job),
    };
    advanced.fired = !late;
    store::advance(pool, job, &advanced, now).await?;
    Ok(())
}

/// Admits the scheduled goal as if the owner had asked for it in the job's conversation. The
/// source message id names the occurrence, so a restart re-admitting it finds the same request.
#[allow(clippy::too_many_arguments)]
async fn admit_goal(
    pool: &SqlitePool,
    rt: &crate::supervisor::SupervisorRuntime,
    job: &JobRow,
    due_at: &str,
    title: &str,
    requirements: &[String],
    project: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    if store::occurrence_done(pool, &job.job_id, due_at).await? {
        return Ok(());
    }
    let origin = job.origin();
    let actor = ActorContext {
        principal: origin.principal.clone(),
        source_adapter: ChannelProvider::from_str(&origin.adapter)
            .unwrap_or(ChannelProvider::Desktop),
        source_message_id: deliver::delivery_key(&job.job_id, due_at),
        source_body: format!("{title}\n\n{}", requirements.join("\n")),
        original_body: None,
        channel_binding_id: origin.binding_id.clone(),
        choices: OwnerChoices::default(),
    };
    // A job stored before checks were required is refused here and reported, never admitted.
    let problem = match crate::supervisor::app_work::submit_from_call(
        title,
        requirements,
        &[],
        crate::supervisor::work_call::WorkerPreference::Any,
        &actor,
    ) {
        Err(rejection) => Some(format!("{}: {}", rejection.code, rejection.message)),
        Ok(mut work) => {
            if let Some(identity) = crate::supervisor::identity_of(pool, &origin.principal).await? {
                match crate::supervisor::app_work::project_of_hints(
                    pool,
                    &identity.supervisor_id,
                    project,
                    None,
                )
                .await
                {
                    Ok(Some(project_id)) => work.project_id = Some(project_id),
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(%error, job = %job.job_id, "scheduled goal project hint was not resolved")
                    }
                }
            }
            match admission::handle_message(pool, rt, &actor, Some(&work), false).await {
                Ok(SubmitOutcome::Admitted(_) | SubmitOutcome::AwaitingOwner(_)) => None,
                Ok(SubmitOutcome::NeedsChoice { missing, detail }) => {
                    Some(format!("{missing}: {detail}"))
                }
                Ok(SubmitOutcome::Conversational { reason }) => Some(reason),
                Err(error) => Some(error.to_string()),
            }
        }
    };
    match problem {
        None => {
            store::claim(pool, &job.job_id, due_at, "admitted", None, now).await?;
        }
        Some(problem) => {
            let message = say(
                &format!(
                    "예약 작업 \u{201c}{}\u{201d}을 시작하지 못했어요: {problem}",
                    job.title
                ),
                &format!(
                    "Scheduled \u{201c}{}\u{201d} could not start: {problem}",
                    job.title
                ),
            );
            send(pool, job, due_at, "failed", Some(&problem), &message, now).await?;
        }
    }
    Ok(())
}

async fn run_watch(
    pool: &SqlitePool,
    job: &JobRow,
    spec: &Value,
    due_at: &str,
    deps: &Deps,
    now: DateTime<Utc>,
) -> Result<()> {
    let condition: Option<WatchCondition> = spec
        .get("condition")
        .cloned()
        .and_then(|condition| serde_json::from_value(condition).ok());
    let Some(condition) = condition else {
        store::advance(pool, job, &moved("failed", None, job), now).await?;
        return Ok(());
    };
    let every = spec
        .get("everySeconds")
        .and_then(Value::as_u64)
        .unwrap_or(tools::DEFAULT_POLL_SECS);
    let expires = spec
        .get("expiresAt")
        .and_then(Value::as_str)
        .and_then(unstamp);
    if expires.is_some_and(|expires| now >= expires) {
        if job.fired_count == 0 {
            let message = say(
                &format!(
                    "감시 \u{201c}{}\u{201d}이 조건을 만나지 못하고 끝났어요.",
                    job.title
                ),
                &format!("Watch \u{201c}{}\u{201d} ended without firing.", job.title),
            );
            send(pool, job, due_at, "expired", None, &message, now).await?;
        }
        store::advance(pool, job, &moved("expired", None, job), now).await?;
        return Ok(());
    }
    let next = now + TimeDelta::seconds(i64::try_from(every).unwrap_or(i64::MAX / 2));
    let created = unstamp(&job.created_at).unwrap_or(now);
    let verdict = watch::evaluate(
        &condition,
        job.watch_state.as_deref(),
        created,
        now,
        deps.probe.as_ref(),
        pool,
        deps.calendar.as_deref(),
    )
    .await;
    let advance = match verdict {
        Verdict::Wait { new_state } => Advance {
            state: "active".into(),
            next_at: Some(next),
            fired: false,
            note: None,
            watch_state: new_state,
            errors: 0,
        },
        Verdict::Fire { message, new_state } => {
            let text = say(
                &format!("감시 \u{201c}{}\u{201d}: {message}", job.title),
                &format!("Watch \u{201c}{}\u{201d}: {message}", job.title),
            );
            send(pool, job, due_at, "delivered", None, &text, now).await?;
            let repeats = condition.repeats();
            Advance {
                state: if repeats { "active" } else { "done" }.into(),
                next_at: repeats.then_some(next),
                fired: true,
                note: None,
                watch_state: new_state,
                errors: 0,
            }
        }
        Verdict::Error(error) => {
            let errors = job.consecutive_errors + 1;
            if errors >= watch::MAX_ERRORS {
                let text = say(
                    &format!(
                        "감시 \u{201c}{}\u{201d}을 {errors}번 연속 확인하지 못해 멈췄어요: {error}",
                        job.title
                    ),
                    &format!(
                        "Watch \u{201c}{}\u{201d} stopped after {errors} failed checks: {error}",
                        job.title
                    ),
                );
                send(pool, job, due_at, "failed", Some(&error), &text, now).await?;
            }
            Advance {
                state: if errors >= watch::MAX_ERRORS {
                    "failed"
                } else {
                    "active"
                }
                .into(),
                next_at: (errors < watch::MAX_ERRORS).then_some(next),
                fired: false,
                note: Some(error),
                watch_state: job.watch_state.clone(),
                errors,
            }
        }
    };
    store::advance(pool, job, &advance, now).await?;
    Ok(())
}

/// The targets of a brief: (occurrence job id, target).
pub(crate) fn brief_targets(
    job: &str,
    settings: &Settings,
    home_session: Option<&str>,
) -> Vec<(String, Target)> {
    let home = home_session.map(|key| Target::Session {
        key: key.to_owned(),
        origin_message_id: None,
    });
    match (settings.brief_target, home) {
        (BriefTarget::App, _) | (_, None) => vec![(format!("{job}-app"), Target::App)],
        (BriefTarget::Home, Some(home)) => vec![(job.to_owned(), home)],
        (BriefTarget::Both, Some(home)) => {
            vec![(job.to_owned(), home), (format!("{job}-app"), Target::App)]
        }
    }
}

async fn phrased(deps: &Deps, settings: &Settings, assembled: String) -> String {
    match deps.phraser.as_ref().filter(|_| settings.phrase) {
        Some(phraser) => phraser.phrase(&assembled).await.unwrap_or(assembled),
        None => assembled,
    }
}

async fn send_brief(
    pool: &SqlitePool,
    targets: &[(String, Target)],
    due_at: &str,
    text: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    for (job_id, target) in targets {
        deliver::deliver(
            pool,
            target,
            &Delivery {
                job_id,
                due_at,
                outcome: "delivered",
                note: None,
                text,
            },
            now,
        )
        .await?;
    }
    Ok(())
}

async fn morning(
    pool: &SqlitePool,
    home_session: Option<&str>,
    settings: &Settings,
    deps: &Deps,
    now: DateTime<Utc>,
    tz: Tz,
) -> Result<()> {
    let due = morning_due(now, settings, tz);
    if now < due {
        return Ok(());
    }
    let due_at = stamp(due);
    let targets = brief_targets(MORNING_JOB, settings, home_session);
    let mut pending = Vec::new();
    for (job_id, target) in targets {
        if !store::occurrence_done(pool, &job_id, &due_at).await? {
            pending.push((job_id, target));
        }
    }
    if pending.is_empty() {
        return Ok(());
    }
    if now - due >= LATE_SKIP {
        // Missed while the hub was down: the away digest covers the gap instead.
        for (job_id, _) in &pending {
            deliver::record_only(
                pool,
                job_id,
                &due_at,
                "skipped_late",
                Some("the hub was not running at brief time"),
                now,
            )
            .await?;
        }
        return Ok(());
    }
    let facts = brief::gather(
        pool,
        BriefKind::Morning,
        now,
        tz,
        deps.calendar.as_deref(),
        deps.probe.as_ref(),
    )
    .await?;
    let text = phrased(
        deps,
        settings,
        brief::render(BriefKind::Morning, &facts, now, tz),
    )
    .await;
    let kind = ProjectBriefKind::Morning;
    // A Projects section that cannot be read or kept is left out; the brief still goes.
    let section = match project_section(pool, deps, kind, MORNING_JOB, &due_at, now).await {
        Ok(section) => section,
        Err(error) => {
            tracing::warn!(%error, "the Projects section failed; the brief goes without it");
            None
        }
    };
    let text = match &section {
        Some(section) => {
            let heading = say("프로젝트", "Projects");
            format!("{text}\n{heading}\n{}", section.text)
        }
        None => text,
    };
    send_brief(pool, &pending, &due_at, &text, now).await?;
    if let Some(section) = section {
        carried(deps, kind, &section, now).await;
    }
    Ok(())
}

/// The Projects section a brief occurrence was given, kept per brief job.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AskedSection {
    due_at: String,
    section: Option<ProjectSection>,
}

/// What the installed [`super::ProjectBrief`] answered for occurrence `due_at` of `job`:
/// `None` when it was not asked yet, `Some(None)` when it had nothing to say.
async fn asked_section(
    pool: &SqlitePool,
    job: &str,
    due_at: &str,
) -> Result<Option<Option<ProjectSection>>> {
    let key = format!("{PROJECTS_ASKED_PREFIX}{job}");
    let Some(stored) = store::state_get(pool, &key).await? else {
        return Ok(None);
    };
    match serde_json::from_str::<AskedSection>(&stored) {
        Ok(asked) if asked.due_at == due_at => Ok(Some(asked.section)),
        Ok(_) => Ok(None),
        Err(error) => {
            tracing::warn!(%error, %key, "a kept Projects section is unreadable; asking again");
            Ok(None)
        }
    }
}

/// The Projects section of occurrence `due_at` of brief `job`, or `None` without a
/// [`super::ProjectBrief`]. It is asked for at most once per occurrence: the answer, `None`
/// included, is kept, so a pass retrying a failed send reuses it instead of asking the model
/// again.
async fn project_section(
    pool: &SqlitePool,
    deps: &Deps,
    kind: ProjectBriefKind,
    job: &str,
    due_at: &str,
    now: DateTime<Utc>,
) -> Result<Option<ProjectSection>> {
    let Some(projects) = deps.projects.as_ref() else {
        return Ok(None);
    };
    if let Some(section) = asked_section(pool, job, due_at).await? {
        return Ok(section);
    }
    let asked = AskedSection {
        due_at: due_at.to_owned(),
        section: projects.projects(kind, now).await,
    };
    let text =
        serde_json::to_string(&asked).map_err(|error| HubError::message(error.to_string()))?;
    store::state_set(pool, &format!("{PROJECTS_ASKED_PREFIX}{job}"), &text, now).await?;
    Ok(asked.section)
}

/// Tells the writer that `section` went out in a brief of `kind`, once that brief was sent. A
/// failure is logged: the items then come again in a later brief, never get lost.
async fn carried(
    deps: &Deps,
    kind: ProjectBriefKind,
    section: &ProjectSection,
    now: DateTime<Utc>,
) {
    let Some(projects) = deps.projects.as_ref() else {
        return;
    };
    if let Err(error) = projects.delivered(kind, section, now).await {
        tracing::warn!(%error, "a sent brief's items were not marked; a later brief repeats them");
    }
}

/// The owner-local times of the project assistant's extra brief windows.
async fn extra_brief_times(pool: &SqlitePool) -> Vec<NaiveTime> {
    match crate::supervisor::settings::load(pool).await {
        Ok(settings) => settings
            .assistant
            .extra_brief_times
            .iter()
            .filter_map(|time| NaiveTime::parse_from_str(time, "%H:%M").ok())
            .collect(),
        Err(error) => {
            tracing::warn!(%error, "the project brief times were not read; no extra window runs");
            Vec::new()
        }
    }
}

/// Today's extra project brief windows that came due. Each is occurrence
/// `brief-projects-HHMM` per brief target, claimed once, and sends only the Projects section:
/// nothing when there is none. A window handled [`LATE_SKIP`] or more after its time is skipped
/// with a note, unless its section was already asked for (a failed send then leaves the items
/// for the next brief).
async fn project_windows(
    pool: &SqlitePool,
    home_session: Option<&str>,
    settings: &Settings,
    deps: &Deps,
    now: DateTime<Utc>,
    tz: Tz,
) -> Result<()> {
    if deps.projects.is_none() {
        return Ok(());
    }
    for time in extra_brief_times(pool).await {
        let due = local_due(now, time, tz);
        if now < due {
            continue;
        }
        let due_at = stamp(due);
        let job = format!("{PROJECTS_JOB}-{}", time.format("%H%M"));
        let mut pending = Vec::new();
        for (job_id, target) in brief_targets(&job, settings, home_session) {
            if !store::occurrence_done(pool, &job_id, &due_at).await? {
                pending.push((job_id, target));
            }
        }
        if pending.is_empty() {
            continue;
        }
        if now - due >= LATE_SKIP {
            if asked_section(pool, &job, &due_at).await?.is_none() {
                for (job_id, _) in &pending {
                    deliver::record_only(
                        pool,
                        job_id,
                        &due_at,
                        "skipped_late",
                        Some("the hub was not running at the project brief time"),
                        now,
                    )
                    .await?;
                }
            }
            continue;
        }
        let kind = ProjectBriefKind::Extra(time);
        let Some(section) = project_section(pool, deps, kind, &job, &due_at, now).await? else {
            continue;
        };
        let at = time.format("%H:%M");
        let title = say(
            &format!("프로젝트 브리핑 — {at}"),
            &format!("Project brief — {at}"),
        );
        let text = format!("{title}\n{}", section.text);
        send_brief(pool, &pending, &due_at, &text, now).await?;
        carried(deps, kind, &section, now).await;
    }
    Ok(())
}

/// The owner's latest own message the hub stored: a chat message he wrote (hub events and
/// system lines excluded) or an app turn.
pub async fn owner_last_activity(pool: &SqlitePool) -> Result<Option<DateTime<Utc>>> {
    let chat: Option<String> = sqlx::query_scalar(
        "SELECT MAX(created_at) FROM messages
          WHERE role = 'user' AND content NOT LIKE '[LANE_EVENT]%' AND content NOT LIKE '[system]%'",
    )
    .fetch_one(pool)
    .await?;
    let app: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(created_at) FROM supervisor_app_transcript WHERE role = 'owner'",
    )
    .fetch_one(pool)
    .await?;
    let chat = chat.as_deref().and_then(parse_stored_time);
    let app = app.and_then(DateTime::<Utc>::from_timestamp_millis);
    Ok(chat.max(app))
}

fn parse_stored_time(text: &str) -> Option<DateTime<Utc>> {
    unstamp(text).or_else(|| {
        NaiveDateTime::parse_from_str(text.trim(), "%Y-%m-%d %H:%M:%S")
            .ok()
            .map(|naive| naive.and_utc())
    })
}

async fn away(
    pool: &SqlitePool,
    home_session: Option<&str>,
    settings: &Settings,
    deps: &Deps,
    now: DateTime<Utc>,
    tz: Tz,
) -> Result<()> {
    let Some(latest) = owner_last_activity(pool).await? else {
        return Ok(());
    };
    let seen = store::state_get(pool, OWNER_SEEN_KEY)
        .await?
        .as_deref()
        .and_then(unstamp);
    let Some(seen) = seen else {
        return store::state_set(pool, OWNER_SEEN_KEY, &stamp(latest), now).await;
    };
    if latest <= seen {
        return Ok(());
    }
    let gap = latest - seen;
    if gap >= TimeDelta::hours(i64::from(settings.away_hours)) {
        let kind = BriefKind::Away { since: seen };
        let facts = brief::gather(
            pool,
            kind,
            now,
            tz,
            deps.calendar.as_deref(),
            deps.probe.as_ref(),
        )
        .await?;
        if brief::has_news(&facts) {
            let text = phrased(deps, settings, brief::render(kind, &facts, now, tz)).await;
            let targets = brief_targets(AWAY_JOB, settings, home_session);
            send_brief(pool, &targets, &stamp(latest), &text, now).await?;
        }
    }
    store::state_set(pool, OWNER_SEEN_KEY, &stamp(latest), now).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secretary::handle::handle;
    use crate::secretary::watch::tests::FakeProbe;
    use crate::secretary::watch::PrSnapshot;
    use serde_json::json;
    use std::sync::Arc;

    const OWNER: &str = "desktop:owner";

    fn seoul() -> Tz {
        chrono_tz::Asia::Seoul
    }

    fn at(text: &str) -> DateTime<Utc> {
        unstamp(text).unwrap()
    }

    fn actor(message_id: &str) -> ActorContext {
        ActorContext {
            principal: OWNER.into(),
            source_adapter: ChannelProvider::Desktop,
            source_message_id: message_id.into(),
            source_body: "secretary test".into(),
            original_body: None,
            channel_binding_id: None,
            choices: OwnerChoices::default(),
        }
    }

    fn quiet() -> Settings {
        Settings {
            brief_enabled: false,
            away_enabled: false,
            ..Settings::default()
        }
    }

    async fn stored(
        pool: &SqlitePool,
        action: &str,
        payload: Value,
        message_id: &str,
        now: DateTime<Utc>,
        deps: &Deps,
    ) -> String {
        let call = tools::parse(action, payload).unwrap();
        let receipt = handle(pool, &actor(message_id), call, now, seoul(), deps)
            .await
            .unwrap();
        receipt["jobId"].as_str().unwrap().to_owned()
    }

    async fn app_texts(pool: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT text FROM supervisor_app_transcript WHERE role = 'supervisor' ORDER BY id",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_reminder_fires_once_at_its_time_and_survives_a_restart() {
        let pool = crate::storage::memory().await.unwrap();
        let deps = Deps::default();
        let t0 = at("2026-12-10T00:00:00Z");
        let id = stored(
            &pool,
            "remind",
            json!({ "text": "stretch", "inSeconds": 300 }),
            "app:1",
            t0,
            &deps,
        )
        .await;
        // Not yet due.
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &quiet(),
            &deps,
            t0 + TimeDelta::seconds(299),
            seoul(),
        )
        .await
        .unwrap();
        assert!(app_texts(&pool).await.is_empty());
        // Due: delivered once, then done.
        let due = t0 + TimeDelta::seconds(300);
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &quiet(),
            &deps,
            due + TimeDelta::seconds(5),
            seoul(),
        )
        .await
        .unwrap();
        assert_eq!(app_texts(&pool).await, vec!["리마인더: stretch".to_owned()]);
        let row = store::get(&pool, &id).await.unwrap().unwrap();
        assert_eq!((row.state.as_str(), row.fired_count), ("done", 1));
        // A crash after the delivery but before the row moved: the claim stops a repeat.
        sqlx::query("UPDATE secretary_jobs SET state = 'active', next_at = ? WHERE job_id = ?")
            .bind(stamp(due))
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &quiet(),
            &deps,
            due + TimeDelta::seconds(10),
            seoul(),
        )
        .await
        .unwrap();
        assert_eq!(app_texts(&pool).await.len(), 1);
        assert_eq!(store::get(&pool, &id).await.unwrap().unwrap().state, "done");
    }

    #[tokio::test]
    async fn an_occurrence_sixty_seconds_late_is_skipped_with_a_note() {
        let pool = crate::storage::memory().await.unwrap();
        let deps = Deps::default();
        let t0 = at("2026-12-10T00:00:00Z");
        let id = stored(
            &pool,
            "remind",
            json!({ "text": "stretch", "inSeconds": 300 }),
            "app:1",
            t0,
            &deps,
        )
        .await;
        let due = t0 + TimeDelta::seconds(300);
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &quiet(),
            &deps,
            due + LATE_SKIP,
            seoul(),
        )
        .await
        .unwrap();
        assert_eq!(
            app_texts(&pool).await,
            vec!["늦게 확인한 리마인더 (09:05 예정): stretch".to_owned()]
        );
        assert_eq!(
            store::occurrence_outcome(&pool, &id, &stamp(due))
                .await
                .unwrap()
                .as_deref(),
            Some("skipped_late")
        );
        // A scheduled post handled late is skipped, and the next run is after now, not a backlog.
        let sched = stored(
            &pool,
            "schedule",
            json!({ "title": "standup", "cron": "0 9 * * *", "post": "standup time" }),
            "app:2",
            t0,
            &deps,
        )
        .await;
        let first = store::get(&pool, &sched)
            .await
            .unwrap()
            .unwrap()
            .next_at()
            .unwrap();
        assert_eq!(first, at("2026-12-11T00:00:00Z"));
        let three_days_late = first + TimeDelta::days(3) + TimeDelta::hours(1);
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &quiet(),
            &deps,
            three_days_late,
            seoul(),
        )
        .await
        .unwrap();
        let texts = app_texts(&pool).await;
        assert_eq!(
            texts.last().unwrap(),
            "예약 작업 \u{201c}standup\u{201d}의 09:00 실행을 늦게 확인해서 건너뛰었어요."
        );
        let row = store::get(&pool, &sched).await.unwrap().unwrap();
        assert_eq!(row.next_at().unwrap(), at("2026-12-15T00:00:00Z"));
        assert_eq!(row.fired_count, 0);
    }

    #[tokio::test]
    async fn a_scheduled_post_runs_each_occurrence() {
        let pool = crate::storage::memory().await.unwrap();
        let deps = Deps::default();
        let t0 = at("2026-12-10T00:00:00Z");
        let id = stored(
            &pool,
            "schedule",
            json!({ "title": "water", "cron": "0 * * * *", "post": "drink water" }),
            "app:1",
            t0,
            &deps,
        )
        .await;
        for hour in 1..=2 {
            let due = t0 + TimeDelta::hours(hour);
            tick(
                &pool,
                &crate::supervisor::SupervisorRuntime::of_test_thread(),
                None,
                &quiet(),
                &deps,
                due,
                seoul(),
            )
            .await
            .unwrap();
        }
        assert_eq!(
            app_texts(&pool).await,
            vec!["[water] drink water".to_owned(); 2]
        );
        let row = store::get(&pool, &id).await.unwrap().unwrap();
        assert_eq!(
            (row.fired_count, row.next_at().unwrap()),
            (2, t0 + TimeDelta::hours(3))
        );
    }

    #[tokio::test]
    async fn a_scheduled_goal_is_admitted_once_per_occurrence() {
        let pool = crate::storage::memory().await.unwrap();
        crate::supervisor::ensure_identity(&pool, OWNER)
            .await
            .unwrap();
        let deps = Deps::default();
        let t0 = at("2026-12-10T00:00:00Z");
        let id = stored(
            &pool,
            "schedule",
            json!({
                "title": "nightly audit",
                "cron": "0 * * * *",
                "goal": { "title": "Audit deps", "requirements": ["cargo audit is clean | check: command [\"cargo\",\"test\"]"] }
            }),
            "app:1",
            t0,
            &deps,
        )
        .await;
        let due = t0 + TimeDelta::hours(1);
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &quiet(),
            &deps,
            due,
            seoul(),
        )
        .await
        .unwrap();
        let outcome = store::occurrence_outcome(&pool, &id, &stamp(due))
            .await
            .unwrap();
        assert!(
            matches!(outcome.as_deref(), Some("admitted" | "failed")),
            "{outcome:?}"
        );
        let requests: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_requests")
            .fetch_one(&pool)
            .await
            .unwrap();
        // Replaying the same occurrence (a crash before the row moved) admits nothing new.
        sqlx::query("UPDATE secretary_jobs SET next_at = ? WHERE job_id = ?")
            .bind(stamp(due))
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &quiet(),
            &deps,
            due + TimeDelta::seconds(1),
            seoul(),
        )
        .await
        .unwrap();
        let again: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_requests")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(requests, again);
        assert_eq!(
            store::get(&pool, &id)
                .await
                .unwrap()
                .unwrap()
                .next_at()
                .unwrap(),
            t0 + TimeDelta::hours(2)
        );
    }

    #[tokio::test]
    async fn a_pr_watch_polls_until_it_fires_then_stops() {
        let pool = crate::storage::memory().await.unwrap();
        let probe = Arc::new(FakeProbe::default());
        let deps = Deps {
            probe: probe.clone(),
            ..Deps::default()
        };
        let t0 = at("2026-12-10T00:00:00Z");
        let id = stored(
            &pool,
            "watch",
            json!({ "title": "release PR", "kind": "pr", "repo": "acme/app", "number": 7, "everySeconds": 60 }),
            "app:1",
            t0,
            &deps,
        )
        .await;
        let snapshot = |state: &str| PrSnapshot {
            state: state.into(),
            ci: watch::CiState::None,
            title: "Release".into(),
        };
        *probe.pr.lock().unwrap() = Some(Ok(snapshot("OPEN")));
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &quiet(),
            &deps,
            t0,
            seoul(),
        )
        .await
        .unwrap();
        assert!(app_texts(&pool).await.is_empty());
        let row = store::get(&pool, &id).await.unwrap().unwrap();
        assert_eq!(row.next_at().unwrap(), t0 + TimeDelta::seconds(60));
        *probe.pr.lock().unwrap() = Some(Ok(snapshot("MERGED")));
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &quiet(),
            &deps,
            t0 + TimeDelta::seconds(60),
            seoul(),
        )
        .await
        .unwrap();
        assert_eq!(
            app_texts(&pool).await,
            vec!["감시 \u{201c}release PR\u{201d}: acme/app#7 Release 머지됐어요".to_owned()]
        );
        assert_eq!(store::get(&pool, &id).await.unwrap().unwrap().state, "done");
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &quiet(),
            &deps,
            t0 + TimeDelta::seconds(120),
            seoul(),
        )
        .await
        .unwrap();
        assert_eq!(probe.calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_watch_fails_after_repeated_errors_and_tells_the_owner() {
        let pool = crate::storage::memory().await.unwrap();
        let probe = Arc::new(FakeProbe::default());
        *probe.url.lock().unwrap() = Some(Err("connection refused".into()));
        let deps = Deps {
            probe: probe.clone(),
            ..Deps::default()
        };
        let t0 = at("2026-12-10T00:00:00Z");
        let id = stored(
            &pool,
            "watch",
            json!({ "title": "site", "kind": "url", "url": "https://example.test/", "status": 200, "everySeconds": 60 }),
            "app:1",
            t0,
            &deps,
        )
        .await;
        for minute in 0..watch::MAX_ERRORS {
            tick(
                &pool,
                &crate::supervisor::SupervisorRuntime::of_test_thread(),
                None,
                &quiet(),
                &deps,
                t0 + TimeDelta::minutes(minute),
                seoul(),
            )
            .await
            .unwrap();
        }
        let row = store::get(&pool, &id).await.unwrap().unwrap();
        assert_eq!(row.state, "failed");
        let texts = app_texts(&pool).await;
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("connection refused"), "{texts:?}");
    }

    #[tokio::test]
    async fn an_unanswered_proposal_expires_with_a_note() {
        let pool = crate::storage::memory().await.unwrap();
        let deps = Deps::default();
        let t0 = at("2026-12-10T00:00:00Z");
        let call = tools::parse(
            "calendar_propose_event",
            json!({ "title": "Dentist", "start": "2026-12-11 09:00", "end": "2026-12-11 10:00" }),
        )
        .unwrap();
        let job = tools::plan(&call, "app:1", t0, seoul()).unwrap().unwrap();
        let (row, _) = store::insert(&pool, &job, &store::Origin::of_actor(&actor("app:1")), t0)
            .await
            .unwrap();
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &quiet(),
            &deps,
            t0 + tools::PROPOSAL_TTL,
            seoul(),
        )
        .await
        .unwrap();
        assert_eq!(
            store::get(&pool, &row.job_id).await.unwrap().unwrap().state,
            "expired"
        );
        assert!(app_texts(&pool).await[0].contains("Dentist"));
    }

    #[tokio::test]
    async fn the_morning_brief_is_sent_once_at_its_time_and_skipped_when_late() {
        let pool = crate::storage::memory().await.unwrap();
        let deps = Deps {
            probe: Arc::new(FakeProbe::default()),
            ..Deps::default()
        };
        let settings = Settings {
            away_enabled: false,
            brief_target: BriefTarget::App,
            ..Settings::default()
        };
        // 08:30 KST on 12/10 is 23:30Z on 12/09.
        let due = at("2026-12-09T23:30:00Z");
        assert_eq!(morning_due(due, &settings, seoul()), due);
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &settings,
            &deps,
            due - TimeDelta::seconds(1),
            seoul(),
        )
        .await
        .unwrap();
        assert!(app_texts(&pool).await.is_empty());
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &settings,
            &deps,
            due + TimeDelta::seconds(2),
            seoul(),
        )
        .await
        .unwrap();
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &settings,
            &deps,
            due + TimeDelta::seconds(30),
            seoul(),
        )
        .await
        .unwrap();
        let texts = app_texts(&pool).await;
        assert_eq!(texts.len(), 1);
        assert!(texts[0].starts_with("아침 브리핑 — 12/10"), "{texts:?}");
        // The next day the hub starts an hour after brief time: skipped, nothing sent.
        let tomorrow = due + TimeDelta::days(1);
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &settings,
            &deps,
            tomorrow + TimeDelta::hours(1),
            seoul(),
        )
        .await
        .unwrap();
        assert_eq!(app_texts(&pool).await.len(), 1);
        assert_eq!(
            store::occurrence_outcome(&pool, "brief-morning-app", &stamp(tomorrow))
                .await
                .unwrap()
                .as_deref(),
            Some("skipped_late")
        );
        // No home conversation: a home-targeted brief goes to the app.
        let home = Settings {
            brief_target: BriefTarget::Home,
            ..settings
        };
        assert_eq!(
            brief_targets(MORNING_JOB, &home, None),
            vec![("brief-morning-app".into(), Target::App)]
        );
    }

    async fn owner_said(pool: &SqlitePool, id: &str, when: DateTime<Utc>) {
        sqlx::query("INSERT INTO messages(id, session_key, role, content, created_at) VALUES(?, 'owner', 'user', 'hi', ?)")
            .bind(id)
            .bind(when.to_rfc3339())
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_owner_returning_after_three_hours_gets_one_away_digest() {
        let pool = crate::storage::memory().await.unwrap();
        let probe = Arc::new(FakeProbe::default());
        probe
            .reviews
            .lock()
            .unwrap()
            .push("Bump deps (acme/app#9)".into());
        let deps = Deps {
            probe,
            ..Deps::default()
        };
        let settings = Settings {
            brief_enabled: false,
            brief_target: BriefTarget::App,
            ..Settings::default()
        };
        let t0 = at("2026-12-10T00:00:00Z");
        owner_said(&pool, "m1", t0).await;
        // A hub event is not the owner.
        sqlx::query("INSERT INTO messages(id, session_key, role, content, created_at) VALUES('e1', 'owner', 'user', '[LANE_EVENT] x', ?)")
            .bind((t0 + TimeDelta::hours(5)).to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &settings,
            &deps,
            t0,
            seoul(),
        )
        .await
        .unwrap();
        // Back after two hours: no digest.
        owner_said(&pool, "m2", t0 + TimeDelta::hours(2)).await;
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &settings,
            &deps,
            t0 + TimeDelta::hours(2),
            seoul(),
        )
        .await
        .unwrap();
        assert!(app_texts(&pool).await.is_empty());
        // Back after three more hours: one digest.
        let back = t0 + TimeDelta::hours(5) + TimeDelta::minutes(10);
        owner_said(&pool, "m3", back).await;
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &settings,
            &deps,
            back,
            seoul(),
        )
        .await
        .unwrap();
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &settings,
            &deps,
            back + TimeDelta::minutes(1),
            seoul(),
        )
        .await
        .unwrap();
        let texts = app_texts(&pool).await;
        assert_eq!(texts.len(), 1);
        assert!(
            texts[0].starts_with("자리 비운 동안 (3시간 10분)"),
            "{texts:?}"
        );
        assert!(texts[0].contains("Bump deps"), "{texts:?}");
    }

    #[tokio::test]
    async fn the_timer_wakes_exactly_when_the_next_job_is_due() {
        let pool = crate::storage::memory().await.unwrap();
        let now = at("2026-12-10T00:00:00Z");
        let settings = quiet();
        super::super::save_settings(&pool, &settings).await.unwrap();
        // Nothing due: the timer still looks again at its ceiling.
        let idle = next_wake(&pool, &settings, now, seoul()).await;
        assert_eq!(idle, now + TimeDelta::from_std(MAX_SLEEP).unwrap());
        let id = stored(
            &pool,
            "remind",
            json!({ "text": "tea", "inSeconds": 30 }),
            "app:1",
            now,
            &Deps::default(),
        )
        .await;
        let due = store::get(&pool, &id)
            .await
            .unwrap()
            .unwrap()
            .next_at()
            .unwrap();
        assert_eq!(due, now + TimeDelta::seconds(30));
        // Sleeps until the reminder instead of polling past it, and a pass at that instant says it.
        let wake = next_wake(&pool, &settings, now, seoul()).await;
        assert_eq!(wake, due);
        tick(
            &pool,
            &crate::supervisor::SupervisorRuntime::of_test_thread(),
            None,
            &settings,
            &Deps::default(),
            wake,
            seoul(),
        )
        .await
        .unwrap();
        assert_eq!(app_texts(&pool).await, vec!["리마인더: tea".to_owned()]);
    }

    #[tokio::test]
    async fn the_timer_wakes_for_a_project_brief_window() {
        let pool = crate::storage::memory().await.unwrap();
        let ceiling = TimeDelta::from_std(MAX_SLEEP).unwrap();
        // 13:00 in Seoul, the first default extra brief time, is 04:00Z.
        let window = at("2026-12-10T04:00:00Z");
        let before = window - TimeDelta::seconds(30);
        assert_eq!(next_wake(&pool, &quiet(), before, seoul()).await, window);
        // Without extra brief times nothing wakes the timer before its ceiling.
        crate::supervisor::settings::set_assistant(
            &pool,
            crate::supervisor::settings::AssistantSettings {
                extra_brief_times: Vec::new(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            next_wake(&pool, &quiet(), before, seoul()).await,
            before + ceiling
        );
    }
}
