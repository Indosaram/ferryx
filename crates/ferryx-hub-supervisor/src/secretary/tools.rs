//! The secretary work actions: typed, closed payloads the model fills in after it has read the
//! owner's words. Natural language is the model's job; every field here is structured, bounded
//! and validated before anything is stored.
//!
//! Two stages. [`parse`] reads the payload of one work request (unknown fields refused, every
//! shape checked). [`plan`] then fixes the times against the clock and the owner's time zone
//! (relative delays, local wall times, cron next runs) and refuses what cannot run: a reminder in
//! the past, a schedule more frequent than its floor, an unknown time zone.
use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeDelta, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::supervisor::work_call::WorkToolRejection;

/// Rejection code of a malformed or invalid secretary request.
pub const INVALID: &str = "SECRETARY_INVALID";

/// Poll floor, default and ceiling of a watch.
pub const MIN_POLL_SECS: u64 = 60;
pub const DEFAULT_POLL_SECS: u64 = 300;
pub const MAX_POLL_SECS: u64 = 86_400;
/// A watch that never fires expires after this long (default and ceiling).
pub const DEFAULT_WATCH_HOURS: u64 = 168;
pub const MAX_WATCH_HOURS: u64 = 720;
/// How far ahead a reminder may be set.
pub const MAX_REMIND_DAYS: i64 = 366;
/// The tightest cron a posting job and a goal-admitting job may use.
pub const MIN_POST_INTERVAL: TimeDelta = TimeDelta::minutes(5);
pub const MIN_GOAL_INTERVAL: TimeDelta = TimeDelta::minutes(15);
/// A calendar proposal waits this long for the owner before it expires.
pub const PROPOSAL_TTL: TimeDelta = TimeDelta::hours(24);
/// Longest window one `calendar_list` call reads.
pub const MAX_CALENDAR_DAYS: u32 = 31;

const MAX_TEXT: usize = 2000;
const MAX_TITLE: usize = 200;
const MAX_ARGV: usize = 32;
const MAX_ARG: usize = 1024;
const MAX_REQUIREMENTS: usize = 10;

/// The action names the hub serves, with the tool names an engine may send instead.
const ACTIONS: &[(&str, &str)] = &[
    ("remind", "remind"),
    ("supervisor_remind", "remind"),
    ("watch", "watch"),
    ("supervisor_watch", "watch"),
    ("schedule", "schedule"),
    ("supervisor_schedule", "schedule"),
    ("list_jobs", "list_jobs"),
    ("supervisor_jobs", "list_jobs"),
    ("cancel_job", "cancel_job"),
    ("supervisor_cancel_job", "cancel_job"),
    ("calendar_list", "calendar_list"),
    ("calendar_propose_event", "calendar_propose_event"),
    ("calendar_decide", "calendar_decide"),
];

fn canonical(action: &str) -> Option<&'static str> {
    ACTIONS
        .iter()
        .find(|(name, _)| *name == action)
        .map(|(_, canonical)| *canonical)
}

/// Whether `action` names a secretary action.
pub fn is_action(action: &str) -> bool {
    canonical(action).is_some()
}

/// What a PR watch waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrUntil {
    Merged,
    Closed,
    CiPassed,
    CiFailed,
    CiFinished,
}

impl PrUntil {
    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "merged" => Self::Merged,
            "closed" => Self::Closed,
            "ci_passed" => Self::CiPassed,
            "ci_failed" => Self::CiFailed,
            "ci_finished" => Self::CiFinished,
            _ => return None,
        })
    }
}

/// One watch condition. Evaluated by the daemon timer; no model runs until it fires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WatchCondition {
    /// A GitHub pull request, read with the owner's `gh` sign-in.
    Pr {
        repo: String,
        number: u64,
        until: PrUntil,
    },
    /// An http(s) URL: fires when the status equals `status` and/or the body contains
    /// `body_contains` (both when both are given).
    Url {
        url: String,
        status: Option<u16>,
        body_contains: Option<String>,
    },
    /// A file: fires when its size or modification time differs from the first observation.
    File { path: String },
    /// A program run without a shell: fires when it exits with `exit_code`.
    Command {
        argv: Vec<String>,
        exit_code: i32,
        cwd: Option<String>,
    },
    /// Mail from a sender (the mail triage's inbox): fires on the first one after the watch.
    Mail { from: String },
    /// Calendar events starting within `within_minutes`; announces each event once and stays
    /// on until the watch expires.
    Calendar {
        within_minutes: u32,
        title_contains: Option<String>,
    },
}

impl WatchCondition {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Pr { .. } => "pr",
            Self::Url { .. } => "url",
            Self::File { .. } => "file",
            Self::Command { .. } => "command",
            Self::Mail { .. } => "mail",
            Self::Calendar { .. } => "calendar",
        }
    }

    /// Whether the watch keeps running after it fired (until it expires or is cancelled).
    pub fn repeats(&self) -> bool {
        matches!(self, Self::Calendar { .. })
    }
}

/// What a scheduled owner job does at each occurrence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JobAction {
    /// Posts `text` in the conversation the job was set in.
    Post { text: String },
    /// Admits a supervisor goal for the owner, as if he had asked for it in that conversation.
    Goal {
        title: String,
        requirements: Vec<String>,
        project: Option<String>,
    },
}

/// One parsed secretary request. Times are still as the model wrote them; [`plan`] fixes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretaryCall {
    Remind {
        text: String,
        at: Option<String>,
        in_seconds: Option<u64>,
    },
    Watch {
        title: String,
        condition: WatchCondition,
        every_seconds: Option<u64>,
        expires_in_hours: Option<u64>,
    },
    Schedule {
        title: String,
        cron: String,
        timezone: Option<String>,
        action: JobAction,
    },
    ListJobs {
        include_finished: bool,
    },
    CancelJob {
        job_id: String,
    },
    CalendarList {
        from: Option<String>,
        days: Option<u32>,
        free_busy: bool,
    },
    CalendarPropose {
        title: String,
        start: String,
        end: String,
        all_day: bool,
        location: Option<String>,
        description: Option<String>,
        connection_id: Option<String>,
    },
    CalendarDecide {
        proposal_id: String,
        approve: bool,
    },
}

impl SecretaryCall {
    /// The stored job kind this call creates, when it creates one.
    pub fn job_prefix(&self) -> Option<&'static str> {
        match self {
            Self::Remind { .. } => Some("rem"),
            Self::Watch { .. } => Some("wat"),
            Self::Schedule { .. } => Some("sch"),
            Self::CalendarPropose { .. } => Some("cal"),
            _ => None,
        }
    }

    /// A stable id for the job this call creates from the owner message `origin_message_id`:
    /// a replayed request names the same job, so it is stored once.
    pub fn job_id(&self, origin_message_id: &str) -> Option<String> {
        let prefix = self.job_prefix()?;
        let mut digest = Sha256::new();
        digest.update(origin_message_id.as_bytes());
        digest.update([0u8]);
        digest.update(format!("{self:?}").as_bytes());
        let hash = digest.finalize();
        let hex: String = hash
            .iter()
            .take(5)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Some(format!("{prefix}-{hex}"))
    }
}

fn invalid(message: impl AsRef<str>) -> WorkToolRejection {
    WorkToolRejection::new(INVALID, message.as_ref())
}

fn serde_invalid(error: serde_json::Error) -> WorkToolRejection {
    invalid(error.to_string())
}

fn bounded(field: &str, value: &str, max: usize) -> Result<String, WorkToolRejection> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(invalid(format!("{field} must not be empty")));
    }
    if trimmed.chars().count() > max {
        return Err(invalid(format!("{field} is longer than {max} characters")));
    }
    Ok(trimmed.to_owned())
}

fn optional_bounded(
    field: &str,
    value: Option<String>,
    max: usize,
) -> Result<Option<String>, WorkToolRejection> {
    match value {
        None => Ok(None),
        Some(value) if value.trim().is_empty() => Ok(None),
        Some(value) => bounded(field, &value, max).map(Some),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RemindPayload {
    text: String,
    #[serde(default)]
    at: Option<String>,
    #[serde(default)]
    in_seconds: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct WatchPayload {
    title: String,
    kind: String,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    number: Option<u64>,
    #[serde(default)]
    until: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    status: Option<u16>,
    #[serde(default)]
    body_contains: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    argv: Option<Vec<String>>,
    #[serde(default)]
    exit_code: Option<i32>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    within_minutes: Option<u32>,
    #[serde(default)]
    title_contains: Option<String>,
    #[serde(default)]
    every_seconds: Option<u64>,
    #[serde(default)]
    expires_in_hours: Option<u64>,
}

impl WatchPayload {
    /// The fields that were given, by name, so a field of another kind can be refused.
    fn given(&self) -> Vec<&'static str> {
        let mut given = Vec::new();
        let mut note = |name: &'static str, present: bool| {
            if present {
                given.push(name);
            }
        };
        note("repo", self.repo.is_some());
        note("number", self.number.is_some());
        note("until", self.until.is_some());
        note("url", self.url.is_some());
        note("status", self.status.is_some());
        note("bodyContains", self.body_contains.is_some());
        note("path", self.path.is_some());
        note("argv", self.argv.is_some());
        note("exitCode", self.exit_code.is_some());
        note("cwd", self.cwd.is_some());
        note("from", self.from.is_some());
        note("withinMinutes", self.within_minutes.is_some());
        note("titleContains", self.title_contains.is_some());
        given
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct GoalPayload {
    title: String,
    requirements: Vec<String>,
    #[serde(default)]
    project: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SchedulePayload {
    title: String,
    cron: String,
    #[serde(default)]
    timezone: Option<String>,
    #[serde(default)]
    post: Option<String>,
    #[serde(default)]
    goal: Option<GoalPayload>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ListPayload {
    #[serde(default)]
    include_finished: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CancelPayload {
    job_id: String,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CalendarListPayload {
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    days: Option<u32>,
    #[serde(default)]
    free_busy: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ProposePayload {
    title: String,
    start: String,
    end: String,
    #[serde(default)]
    all_day: bool,
    #[serde(default)]
    location: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    connection_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DecidePayload {
    proposal_id: String,
    decision: String,
}

fn payload_or_empty<T: for<'de> Deserialize<'de> + Default>(
    payload: Value,
) -> Result<T, WorkToolRejection> {
    if payload.is_null() {
        return Ok(T::default());
    }
    serde_json::from_value(payload).map_err(serde_invalid)
}

/// Parses the payload of secretary `action`. Shapes only; times are checked by [`plan`].
pub fn parse(action: &str, payload: Value) -> Result<SecretaryCall, WorkToolRejection> {
    match canonical(action) {
        Some("remind") => {
            let payload: RemindPayload = serde_json::from_value(payload).map_err(serde_invalid)?;
            let text = bounded("text", &payload.text, MAX_TEXT)?;
            let at = payload.at.filter(|at| !at.trim().is_empty());
            match (&at, payload.in_seconds) {
                (Some(_), Some(_)) => Err(invalid("give either at or inSeconds, not both")),
                (None, None) => Err(invalid("a reminder needs at or inSeconds")),
                (None, Some(0)) => Err(invalid("inSeconds must be at least 1")),
                _ => Ok(SecretaryCall::Remind {
                    text,
                    at,
                    in_seconds: payload.in_seconds,
                }),
            }
        }
        Some("watch") => parse_watch(serde_json::from_value(payload).map_err(serde_invalid)?),
        Some("schedule") => {
            let payload: SchedulePayload =
                serde_json::from_value(payload).map_err(serde_invalid)?;
            let title = bounded("title", &payload.title, MAX_TITLE)?;
            let cron = bounded("cron", &payload.cron, 200)?;
            if cron.starts_with("once:") || cron.split_whitespace().count() < 5 {
                return Err(invalid(
                    "cron must be a cron expression of five to seven fields; use remind for a one-shot",
                ));
            }
            let action = match (payload.post, payload.goal) {
                (Some(_), Some(_)) => return Err(invalid("give either post or goal, not both")),
                (None, None) => return Err(invalid("a scheduled job needs post or goal")),
                (Some(text), None) => JobAction::Post {
                    text: bounded("post", &text, MAX_TEXT)?,
                },
                (None, Some(goal)) => {
                    let title = bounded("goal.title", &goal.title, MAX_TITLE)?;
                    if goal.requirements.is_empty() || goal.requirements.len() > MAX_REQUIREMENTS {
                        return Err(invalid(format!(
                            "goal.requirements needs 1 to {MAX_REQUIREMENTS} checkable requirements"
                        )));
                    }
                    let requirements = goal
                        .requirements
                        .iter()
                        .map(|text| bounded("goal.requirements[]", text, MAX_TEXT))
                        .collect::<Result<Vec<_>, _>>()?;
                    // Each run is admitted like the owner's own submit, so every requirement
                    // must carry a check Ferryx runs itself; refuse now rather than at 3 a.m.
                    crate::supervisor::app_work::requirements_from_call(
                        &requirements,
                        &[],
                        crate::supervisor::app_work::MissingCheck::Refuse,
                    )?;
                    JobAction::Goal {
                        title,
                        requirements,
                        project: optional_bounded("goal.project", goal.project, 200)?,
                    }
                }
            };
            Ok(SecretaryCall::Schedule {
                title,
                cron,
                timezone: optional_bounded("timezone", payload.timezone, 64)?,
                action,
            })
        }
        Some("list_jobs") => {
            let payload: ListPayload = payload_or_empty(payload)?;
            Ok(SecretaryCall::ListJobs {
                include_finished: payload.include_finished,
            })
        }
        Some("cancel_job") => {
            let payload: CancelPayload = serde_json::from_value(payload).map_err(serde_invalid)?;
            Ok(SecretaryCall::CancelJob {
                job_id: bounded("jobId", &payload.job_id, 64)?,
            })
        }
        Some("calendar_list") => {
            let payload: CalendarListPayload = payload_or_empty(payload)?;
            if let Some(days) = payload.days {
                if days == 0 || days > MAX_CALENDAR_DAYS {
                    return Err(invalid(format!("days must be 1 to {MAX_CALENDAR_DAYS}")));
                }
            }
            Ok(SecretaryCall::CalendarList {
                from: optional_bounded("from", payload.from, 64)?,
                days: payload.days,
                free_busy: payload.free_busy,
            })
        }
        Some("calendar_propose_event") => {
            let payload: ProposePayload = serde_json::from_value(payload).map_err(serde_invalid)?;
            Ok(SecretaryCall::CalendarPropose {
                title: bounded("title", &payload.title, 300)?,
                start: bounded("start", &payload.start, 64)?,
                end: bounded("end", &payload.end, 64)?,
                all_day: payload.all_day,
                location: optional_bounded("location", payload.location, 500)?,
                description: optional_bounded("description", payload.description, MAX_TEXT)?,
                connection_id: optional_bounded("connectionId", payload.connection_id, 64)?,
            })
        }
        Some("calendar_decide") => {
            let payload: DecidePayload = serde_json::from_value(payload).map_err(serde_invalid)?;
            let approve = match payload.decision.trim() {
                "approve" => true,
                "decline" => false,
                _ => return Err(invalid("decision must be approve or decline")),
            };
            Ok(SecretaryCall::CalendarDecide {
                proposal_id: bounded("proposalId", &payload.proposal_id, 64)?,
                approve,
            })
        }
        _ => Err(WorkToolRejection::new(
            "SUPERVISOR_WORK_UNKNOWN_ACTION",
            "the work request names no known action",
        )),
    }
}

fn parse_watch(payload: WatchPayload) -> Result<SecretaryCall, WorkToolRejection> {
    let title = bounded("title", &payload.title, MAX_TITLE)?;
    let kind = payload.kind.trim().to_owned();
    let allowed: &[&str] = match kind.as_str() {
        "pr" => &["repo", "number", "until"],
        "url" => &["url", "status", "bodyContains"],
        "file" => &["path"],
        "command" => &["argv", "exitCode", "cwd"],
        "mail" => &["from"],
        "calendar" => &["withinMinutes", "titleContains"],
        other => {
            return Err(invalid(format!(
                "unknown watch kind {other:?}; use pr, url, file, command, mail or calendar"
            )))
        }
    };
    if let Some(stray) = payload
        .given()
        .into_iter()
        .find(|name| !allowed.contains(name))
    {
        return Err(invalid(format!("{stray} does not apply to a {kind} watch")));
    }
    if let Some(every) = payload.every_seconds {
        if !(MIN_POLL_SECS..=MAX_POLL_SECS).contains(&every) {
            return Err(invalid(format!(
                "everySeconds must be {MIN_POLL_SECS} to {MAX_POLL_SECS}"
            )));
        }
    }
    if let Some(hours) = payload.expires_in_hours {
        if hours == 0 || hours > MAX_WATCH_HOURS {
            return Err(invalid(format!(
                "expiresInHours must be 1 to {MAX_WATCH_HOURS}"
            )));
        }
    }
    let condition = match kind.as_str() {
        "pr" => {
            let repo = payload.repo.unwrap_or_default();
            let repo = repo.trim();
            let valid_repo = repo.split('/').count() == 2
                && repo.split('/').all(|part| {
                    !part.is_empty()
                        && part
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                });
            if !valid_repo {
                return Err(invalid("repo must be owner/name"));
            }
            let number = payload
                .number
                .filter(|number| *number > 0)
                .ok_or_else(|| invalid("number must be the pull request number"))?;
            let until = payload.until.as_deref().map(str::trim).unwrap_or("merged");
            let until = PrUntil::parse(until).ok_or_else(|| {
                invalid("until must be merged, closed, ci_passed, ci_failed or ci_finished")
            })?;
            WatchCondition::Pr {
                repo: repo.to_owned(),
                number,
                until,
            }
        }
        "url" => {
            let raw = payload.url.unwrap_or_default();
            let parsed = url::Url::parse(raw.trim()).map_err(|_| invalid("url is not a URL"))?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                return Err(invalid("url must be an http or https URL"));
            }
            let body_contains = optional_bounded("bodyContains", payload.body_contains, 500)?;
            if payload.status.is_none() && body_contains.is_none() {
                return Err(invalid("a url watch needs status, bodyContains or both"));
            }
            if let Some(status) = payload.status {
                if !(100..=599).contains(&status) {
                    return Err(invalid("status must be an HTTP status code"));
                }
            }
            WatchCondition::Url {
                url: parsed.to_string(),
                status: payload.status,
                body_contains,
            }
        }
        "file" => {
            let path = bounded("path", &payload.path.unwrap_or_default(), 4096)?;
            if !std::path::Path::new(&path).is_absolute() {
                return Err(invalid("path must be absolute"));
            }
            WatchCondition::File { path }
        }
        "command" => {
            let argv = payload.argv.unwrap_or_default();
            if argv.is_empty() || argv.len() > MAX_ARGV {
                return Err(invalid(format!("argv needs 1 to {MAX_ARGV} words")));
            }
            if argv[0].trim().is_empty() {
                return Err(invalid("argv[0] must name a program"));
            }
            if argv
                .iter()
                .any(|arg| arg.len() > MAX_ARG || arg.contains('\0'))
            {
                return Err(invalid(format!(
                    "every argv word must be at most {MAX_ARG} bytes"
                )));
            }
            let cwd = optional_bounded("cwd", payload.cwd, 4096)?;
            if cwd
                .as_deref()
                .is_some_and(|cwd| !std::path::Path::new(cwd).is_absolute())
            {
                return Err(invalid("cwd must be absolute"));
            }
            WatchCondition::Command {
                argv,
                exit_code: payload.exit_code.unwrap_or(0),
                cwd,
            }
        }
        "mail" => WatchCondition::Mail {
            from: bounded("from", &payload.from.unwrap_or_default(), 200)?,
        },
        _ => {
            let within = payload.within_minutes.unwrap_or(15);
            if within == 0 || within > 1440 {
                return Err(invalid("withinMinutes must be 1 to 1440"));
            }
            WatchCondition::Calendar {
                within_minutes: within,
                title_contains: optional_bounded("titleContains", payload.title_contains, 200)?,
            }
        }
    };
    Ok(SecretaryCall::Watch {
        title,
        condition,
        every_seconds: payload.every_seconds,
        expires_in_hours: payload.expires_in_hours,
    })
}

/// A time the model wrote: RFC 3339 with an offset, or a wall time (`2026-12-10 09:00`,
/// `2026-12-10T09:00[:00]`) or a date (`2026-12-10`, its midnight) in `tz`. A wall time that does
/// not exist (a DST gap) is refused; an ambiguous one takes the earlier instant.
pub fn parse_when(text: &str, tz: Tz) -> Option<DateTime<Utc>> {
    let text = text.trim();
    if let Ok(at) = DateTime::parse_from_rfc3339(text) {
        return Some(at.with_timezone(&Utc));
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, format) {
            return tz
                .from_local_datetime(&naive)
                .earliest()
                .map(|at| at.with_timezone(&Utc));
        }
    }
    let date = NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()?;
    tz.from_local_datetime(&date.and_hms_opt(0, 0, 0)?)
        .earliest()
        .map(|at| at.with_timezone(&Utc))
}

/// The owner's time zone `name`, or `fallback`.
pub fn zone_of(name: Option<&str>, fallback: Tz) -> Result<Tz, WorkToolRejection> {
    match name.map(str::trim).filter(|name| !name.is_empty()) {
        None => Ok(fallback),
        Some(name) => name
            .parse::<Tz>()
            .map_err(|_| invalid(format!("unknown time zone {name:?}; use an IANA name"))),
    }
}

/// The kind of a stored owner job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Remind,
    Watch,
    Schedule,
    CalendarProposal,
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Remind => "remind",
            Self::Watch => "watch",
            Self::Schedule => "schedule",
            Self::CalendarProposal => "calendar_proposal",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "remind" => Self::Remind,
            "watch" => Self::Watch,
            "schedule" => Self::Schedule,
            "calendar_proposal" => Self::CalendarProposal,
            _ => return None,
        })
    }
}

/// A job ready to store: its first `next_at` is fixed against the clock.
#[derive(Debug, Clone, PartialEq)]
pub struct NewJob {
    pub job_id: String,
    pub kind: JobKind,
    pub title: String,
    pub spec: Value,
    pub state: &'static str,
    pub next_at: DateTime<Utc>,
}

/// The cron's next run after `after` in `tz`.
pub fn cron_next(
    cron: &str,
    tz: Tz,
    after: DateTime<Utc>,
) -> Result<DateTime<Utc>, WorkToolRejection> {
    crate::cron_payload::next_run_tz(cron, after, Some(tz.name()))
        .map_err(|error| invalid(error.to_string()))
}

/// Fixes the times of a job-creating call. `origin_message_id` names the owner message the
/// call came from (the job id derives from it). Calls that create no job return `None`.
pub fn plan(
    call: &SecretaryCall,
    origin_message_id: &str,
    now: DateTime<Utc>,
    owner_tz: Tz,
) -> Result<Option<NewJob>, WorkToolRejection> {
    let Some(job_id) = call.job_id(origin_message_id) else {
        return Ok(None);
    };
    let job = match call {
        SecretaryCall::Remind {
            text,
            at,
            in_seconds,
        } => {
            let due = match (at, in_seconds) {
                (Some(at), _) => parse_when(at, owner_tz).ok_or_else(|| {
                    invalid("at must be RFC 3339 or a local time like 2026-12-10 09:00")
                })?,
                (None, Some(seconds)) => {
                    let seconds = i64::try_from(*seconds).unwrap_or(i64::MAX);
                    now.checked_add_signed(
                        TimeDelta::try_seconds(seconds).unwrap_or(TimeDelta::MAX),
                    )
                    .ok_or_else(|| invalid("inSeconds is too large"))?
                }
                (None, None) => return Err(invalid("a reminder needs at or inSeconds")),
            };
            if due <= now {
                return Err(invalid("the reminder time is not in the future"));
            }
            if due - now > TimeDelta::days(MAX_REMIND_DAYS) {
                return Err(invalid(format!(
                    "a reminder may be at most {MAX_REMIND_DAYS} days ahead"
                )));
            }
            NewJob {
                job_id,
                kind: JobKind::Remind,
                title: truncate(text, MAX_TITLE),
                spec: json!({ "text": text, "dueAt": stamp(due) }),
                state: "active",
                next_at: due,
            }
        }
        SecretaryCall::Watch {
            title,
            condition,
            every_seconds,
            expires_in_hours,
        } => {
            let every = every_seconds.unwrap_or(DEFAULT_POLL_SECS);
            let hours = expires_in_hours.unwrap_or(DEFAULT_WATCH_HOURS);
            let expires = now + TimeDelta::hours(i64::try_from(hours).unwrap_or(1));
            NewJob {
                job_id,
                kind: JobKind::Watch,
                title: title.clone(),
                spec: json!({
                    "condition": condition,
                    "everySeconds": every,
                    "expiresAt": stamp(expires),
                }),
                state: "active",
                // The first look is at once: a condition already true fires on the next tick,
                // and a file watch takes its baseline.
                next_at: now,
            }
        }
        SecretaryCall::Schedule {
            title,
            cron,
            timezone,
            action,
        } => {
            let tz = zone_of(timezone.as_deref(), owner_tz)?;
            let first = cron_next(cron, tz, now)?;
            let second = cron_next(cron, tz, first)?;
            let floor = match action {
                JobAction::Post { .. } => MIN_POST_INTERVAL,
                JobAction::Goal { .. } => MIN_GOAL_INTERVAL,
            };
            if second - first < floor {
                return Err(invalid(format!(
                    "this schedule runs every {} minutes; the floor is {} minutes",
                    (second - first).num_minutes(),
                    floor.num_minutes()
                )));
            }
            NewJob {
                job_id,
                kind: JobKind::Schedule,
                title: title.clone(),
                spec: json!({ "cron": cron, "timezone": tz.name(), "action": action }),
                state: "active",
                next_at: first,
            }
        }
        SecretaryCall::CalendarPropose {
            title,
            start,
            end,
            all_day,
            location,
            description,
            connection_id,
        } => {
            let start_at = parse_when(start, owner_tz)
                .ok_or_else(|| invalid("start must be RFC 3339 or a local time"))?;
            let end_at = parse_when(end, owner_tz)
                .ok_or_else(|| invalid("end must be RFC 3339 or a local time"))?;
            let draft = ferryx_calendar::EventDraft {
                calendar_id: None,
                title: title.clone(),
                start: start_at,
                end: end_at,
                all_day: *all_day,
                location: location.clone(),
                description: description.clone(),
                time_zone: owner_tz.name().to_owned(),
            };
            draft
                .validate()
                .map_err(|error| invalid(error.to_string()))?;
            if end_at <= now {
                return Err(invalid("the event is already over"));
            }
            NewJob {
                job_id,
                kind: JobKind::CalendarProposal,
                title: truncate(title, MAX_TITLE),
                spec: json!({ "draft": draft, "connectionId": connection_id }),
                state: "pending_approval",
                next_at: now + PROPOSAL_TTL,
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(job))
}

/// The fixed-width UTC stamp every secretary time is stored as, so text order is time order.
pub fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Reads a stored stamp (or any RFC 3339 text).
pub fn unstamp(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text.trim())
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

fn truncate(text: &str, max: usize) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() <= max {
        return line.to_owned();
    }
    let mut cut: String = line.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}
