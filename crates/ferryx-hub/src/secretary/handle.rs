//! Serves one secretary work action for the owner's own turn: stores reminders, watches,
//! scheduled jobs and calendar proposals against the conversation he asked in, lists and
//! cancels them, reads his calendars, and writes a proposed event only after he approved it.
//!
//! A calendar write needs two turns: `calendar_propose_event` stores a proposal and answers its
//! id; `calendar_decide` with `approve` is honoured only in a later owner message whose own text
//! names that id. The model can propose, and can relay the owner's decision, but it cannot make
//! the owner's message say something it does not.
use chrono::{DateTime, TimeDelta, Utc};
use chrono_tz::Tz;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::store::{self, JobRow, Origin};
use super::tools::{self, JobKind, SecretaryCall, INVALID, MAX_CALENDAR_DAYS};
use super::Deps;
use crate::supervisor::work_call::WorkToolRejection;
use crate::supervisor::admission::ActorContext;

/// No calendar is connected, or none can take the write.
pub const CALENDAR_UNAVAILABLE: &str = "SECRETARY_CALENDAR_UNAVAILABLE";
/// A calendar write the owner's own message did not approve.
pub const APPROVAL_REQUIRED: &str = "SECRETARY_APPROVAL_REQUIRED";
/// The calendar refused or failed the approved write.
pub const CALENDAR_FAILED: &str = "SECRETARY_CALENDAR_FAILED";

fn store_error(error: crate::error::HubError) -> WorkToolRejection {
    WorkToolRejection::new("SECRETARY_STORE", &error.to_string())
}

fn local(at: DateTime<Utc>, tz: Tz) -> String {
    at.with_timezone(&tz)
        .format("%Y-%m-%d %H:%M %Z")
        .to_string()
}

fn job_json(job: &JobRow, tz: Tz) -> Value {
    json!({
        "jobId": job.job_id,
        "kind": job.kind,
        "title": job.title,
        "state": job.state,
        "nextAt": job.next_at().map(|at| local(at, tz)),
        "firedCount": job.fired_count,
        "lastNote": job.last_note,
    })
}

/// [`handle`] with the clock, the owner time zone and the daemon's installed dependencies.
pub async fn handle_installed(
    pool: &SqlitePool,
    actor: &ActorContext,
    call: SecretaryCall,
) -> Result<Value, WorkToolRejection> {
    handle(
        pool,
        actor,
        call,
        Utc::now(),
        super::owner_timezone(),
        &super::installed(),
    )
    .await
}

/// Serves `call` for `actor`, the owner's authenticated turn.
pub async fn handle(
    pool: &SqlitePool,
    actor: &ActorContext,
    call: SecretaryCall,
    now: DateTime<Utc>,
    tz: Tz,
    deps: &Deps,
) -> Result<Value, WorkToolRejection> {
    match call {
        SecretaryCall::ListJobs { include_finished } => {
            let jobs = store::list(pool, &actor.principal, include_finished)
                .await
                .map_err(store_error)?;
            Ok(json!({ "jobs": jobs.iter().map(|job| job_json(job, tz)).collect::<Vec<_>>() }))
        }
        SecretaryCall::CancelJob { job_id } => {
            let cancelled = store::finish_owned(
                pool,
                &job_id,
                &actor.principal,
                "cancelled",
                Some("cancelled by the owner"),
                now,
            )
            .await
            .map_err(store_error)?;
            if !cancelled {
                return Err(WorkToolRejection::new(
                    "NOT_FOUND",
                    "no live job with that id for this owner",
                ));
            }
            super::poke();
            Ok(json!({ "jobId": job_id, "state": "cancelled" }))
        }
        SecretaryCall::CalendarList {
            from,
            days,
            free_busy,
        } => calendar_list(deps, from.as_deref(), days, free_busy, now, tz).await,
        SecretaryCall::CalendarDecide {
            proposal_id,
            approve,
        } => decide(pool, actor, &proposal_id, approve, now, tz, deps).await,
        SecretaryCall::CalendarPropose {
            ref connection_id, ..
        } => {
            let connection = writable_connection(deps, connection_id.as_deref())?;
            let mut job = tools::plan(&call, &actor.source_message_id, now, tz)?
                .ok_or_else(|| WorkToolRejection::new(INVALID, "nothing to propose"))?;
            job.spec["connectionId"] = Value::String(connection.clone());
            let (row, created) = store::insert(pool, &job, &Origin::of_actor(actor), now)
                .await
                .map_err(store_error)?;
            super::poke();
            let draft = row.spec().get("draft").cloned().unwrap_or(Value::Null);
            Ok(json!({
                "proposalId": row.job_id,
                "created": created,
                "state": row.state,
                "connectionId": connection,
                "draft": draft,
                "expiresAt": row.next_at().map(|at| local(at, tz)),
                "nextStep": format!(
                    "Show the owner this event and ask him to approve it by replying with {}; \
                     nothing is written to his calendar before that.",
                    row.job_id
                ),
            }))
        }
        call @ (SecretaryCall::Remind { .. }
        | SecretaryCall::Watch { .. }
        | SecretaryCall::Schedule { .. }) => {
            if let SecretaryCall::Watch {
                condition: tools::WatchCondition::Calendar { .. },
                ..
            } = &call
            {
                if !has_calendar(deps) {
                    return Err(WorkToolRejection::new(
                        CALENDAR_UNAVAILABLE,
                        "no calendar is connected (ferryx-cli calendar connect <provider>)",
                    ));
                }
            }
            let job = tools::plan(&call, &actor.source_message_id, now, tz)?
                .ok_or_else(|| WorkToolRejection::new(INVALID, "nothing to store"))?;
            let (row, created) = store::insert(pool, &job, &Origin::of_actor(actor), now)
                .await
                .map_err(store_error)?;
            super::poke();
            let mut receipt = job_json(&row, tz);
            receipt["created"] = Value::Bool(created);
            Ok(receipt)
        }
    }
}

fn has_calendar(deps: &Deps) -> bool {
    deps.calendar.as_ref().is_some_and(|registry| {
        registry
            .connections()
            .is_ok_and(|connections| !connections.is_empty())
    })
}

/// The connection a proposal writes to: the one named, or the first writable one.
fn writable_connection(deps: &Deps, named: Option<&str>) -> Result<String, WorkToolRejection> {
    let unavailable = |message: &str| WorkToolRejection::new(CALENDAR_UNAVAILABLE, message);
    let registry = deps.calendar.as_ref().ok_or_else(|| {
        unavailable("no calendar is connected (ferryx-cli calendar connect <provider>)")
    })?;
    let connections = registry.connections().map_err(|error| {
        unavailable(&format!(
            "the calendar connections could not be read: {error}"
        ))
    })?;
    let writable = |connection: &&ferryx_calendar::Connection| {
        registry
            .provider(&connection.id)
            .is_ok_and(|provider| provider.writable())
    };
    match named {
        Some(id) => {
            let connection = connections
                .iter()
                .find(|connection| connection.id == id)
                .ok_or_else(|| unavailable(&format!("no calendar connection {id:?}")))?;
            if !writable(&connection) {
                return Err(unavailable(&format!("{id:?} is a read-only subscription")));
            }
            Ok(connection.id.clone())
        }
        None => connections
            .iter()
            .find(writable)
            .map(|connection| connection.id.clone())
            .ok_or_else(|| unavailable("no connected calendar can take a new event")),
    }
}

async fn calendar_list(
    deps: &Deps,
    from: Option<&str>,
    days: Option<u32>,
    free_busy: bool,
    now: DateTime<Utc>,
    tz: Tz,
) -> Result<Value, WorkToolRejection> {
    let registry = deps
        .calendar
        .as_ref()
        .filter(|_| has_calendar(deps))
        .ok_or_else(|| {
            WorkToolRejection::new(
                CALENDAR_UNAVAILABLE,
                "no calendar is connected (ferryx-cli calendar connect <provider>)",
            )
        })?;
    let start = match from {
        Some(text) => tools::parse_when(text, tz).ok_or_else(|| {
            WorkToolRejection::new(INVALID, "from must be RFC 3339, a local time or a date")
        })?,
        None => now,
    };
    let days = days.unwrap_or(1).clamp(1, MAX_CALENDAR_DAYS);
    let window = ferryx_calendar::TimeWindow::new(start, start + TimeDelta::days(i64::from(days)));
    let read = registry.events_in(&window).await;
    let failures: Vec<Value> = read
        .failures
        .iter()
        .map(|(connection_id, error)| json!({ "connectionId": connection_id, "error": error.to_string() }))
        .collect();
    if free_busy {
        let busy = read.busy(&window);
        return Ok(json!({
            "from": local(window.start, tz),
            "to": local(window.end, tz),
            "busy": busy
                .iter()
                .map(|block| json!({ "start": local(block.start, tz), "end": local(block.end, tz) }))
                .collect::<Vec<_>>(),
            "failures": failures,
        }));
    }
    Ok(json!({
        "from": local(window.start, tz),
        "to": local(window.end, tz),
        "events": read
            .events
            .iter()
            .map(|event| json!({
                "title": event.title,
                "start": local(event.start, tz),
                "end": local(event.end, tz),
                "allDay": event.all_day,
                "location": event.location,
                "connectionId": event.connection_id,
            }))
            .collect::<Vec<_>>(),
        "failures": failures,
    }))
}

/// Whether the owner's own message `body` names `proposal_id` (case-insensitive, as a word).
fn names_proposal(body: &str, proposal_id: &str) -> bool {
    let body = body.to_ascii_lowercase();
    let wanted = proposal_id.to_ascii_lowercase();
    body.match_indices(&wanted).any(|(at, _)| {
        let before = body[..at].chars().next_back();
        let after = body[at + wanted.len()..].chars().next();
        let boundary = |c: Option<char>| c.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '-');
        boundary(before) && boundary(after)
    })
}

async fn decide(
    pool: &SqlitePool,
    actor: &ActorContext,
    proposal_id: &str,
    approve: bool,
    now: DateTime<Utc>,
    tz: Tz,
    deps: &Deps,
) -> Result<Value, WorkToolRejection> {
    let job = store::get(pool, proposal_id)
        .await
        .map_err(store_error)?
        .filter(|job| {
            job.kind() == Some(JobKind::CalendarProposal) && job.owner_principal == actor.principal
        })
        .ok_or_else(|| {
            WorkToolRejection::new("NOT_FOUND", "no such calendar proposal for this owner")
        })?;
    if job.state != "pending_approval" {
        return Err(WorkToolRejection::new(
            INVALID,
            &format!("the proposal is already {}", job.state),
        ));
    }
    if job.origin_message_id == actor.source_message_id
        || !names_proposal(&actor.source_body, &job.job_id)
    {
        return Err(WorkToolRejection::new(
            APPROVAL_REQUIRED,
            &format!(
                "only the owner decides a proposal: his own later message must name {}",
                job.job_id
            ),
        ));
    }
    if !approve {
        store::finish_owned(
            pool,
            &job.job_id,
            &actor.principal,
            "declined",
            Some("declined by the owner"),
            now,
        )
        .await
        .map_err(store_error)?;
        super::poke();
        return Ok(json!({ "proposalId": job.job_id, "state": "declined" }));
    }
    approve_proposal(pool, &job, now, tz, deps).await
}

/// Writes an approved proposal. The proposal leaves `pending_approval` before the write, so a
/// retry or a second approval never writes the event twice; a failed write leaves it `failed`.
pub async fn approve_proposal(
    pool: &SqlitePool,
    job: &JobRow,
    now: DateTime<Utc>,
    tz: Tz,
    deps: &Deps,
) -> Result<Value, WorkToolRejection> {
    let spec = job.spec();
    let draft: ferryx_calendar::EventDraft = spec
        .get("draft")
        .cloned()
        .and_then(|draft| serde_json::from_value(draft).ok())
        .ok_or_else(|| WorkToolRejection::new(INVALID, "the stored proposal is unreadable"))?;
    let connection_id = spec
        .get("connectionId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let claimed = store::advance(
        pool,
        job,
        &store::Advance {
            state: "approved".into(),
            next_at: None,
            fired: false,
            note: Some("approved by the owner".into()),
            watch_state: job.watch_state.clone(),
            errors: job.consecutive_errors,
        },
        now,
    )
    .await
    .map_err(store_error)?;
    if !claimed {
        return Err(WorkToolRejection::new(
            INVALID,
            "the proposal was decided meanwhile",
        ));
    }
    super::poke();
    let written = match deps.calendar.as_ref() {
        None => Err("no calendar is connected".to_owned()),
        Some(registry) => match registry.provider(&connection_id) {
            Err(error) => Err(error.to_string()),
            Ok(provider) => provider
                .create_event(&draft)
                .await
                .map_err(|error| error.to_string()),
        },
    };
    let approved = store::get(pool, &job.job_id)
        .await
        .map_err(store_error)?
        .unwrap_or_else(|| job.clone());
    match written {
        Ok(event) => {
            let note = format!("created event {} in {}", event.event_id, connection_id);
            store::advance(
                pool,
                &approved,
                &store::Advance {
                    state: "approved".into(),
                    next_at: None,
                    fired: true,
                    note: Some(note),
                    watch_state: None,
                    errors: 0,
                },
                now,
            )
            .await
            .map_err(store_error)?;
            Ok(json!({
                "proposalId": job.job_id,
                "state": "approved",
                "eventId": event.event_id,
                "title": event.title,
                "start": local(event.start, tz),
                "end": local(event.end, tz),
            }))
        }
        Err(error) => {
            store::advance(
                pool,
                &approved,
                &store::Advance {
                    state: "failed".into(),
                    next_at: None,
                    fired: false,
                    note: Some(format!("calendar write failed: {error}")),
                    watch_state: None,
                    errors: approved.consecutive_errors + 1,
                },
                now,
            )
            .await
            .map_err(store_error)?;
            Err(WorkToolRejection::new(CALENDAR_FAILED, &error))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::secretary::tests_support::ics_registry;
    use crate::supervisor::admission::OwnerChoices;
    use crate::supervisor::ChannelProvider;

    const OWNER: &str = "slack:T1:U-owner";

    fn now() -> DateTime<Utc> {
        tools::unstamp("2026-12-10T00:00:00Z").unwrap()
    }

    fn seoul() -> Tz {
        chrono_tz::Asia::Seoul
    }

    fn actor(message_id: &str, body: &str) -> ActorContext {
        ActorContext {
            principal: OWNER.into(),
            source_adapter: ChannelProvider::Desktop,
            source_message_id: message_id.into(),
            source_body: body.into(),
            original_body: None,
            channel_binding_id: None,
            choices: OwnerChoices::default(),
        }
    }

    fn call(action: &str, payload: Value) -> SecretaryCall {
        tools::parse(action, payload).unwrap()
    }

    #[tokio::test]
    async fn a_reminder_is_stored_once_listed_and_cancelled() {
        let pool = crate::storage::memory().await.unwrap();
        let deps = Deps::default();
        let remind = call(
            "supervisor_remind",
            json!({ "text": "call mom", "inSeconds": 600 }),
        );
        let asked = actor("app:1", "remind me to call mom in 10 minutes");
        let first = handle(&pool, &asked, remind.clone(), now(), seoul(), &deps)
            .await
            .unwrap();
        assert_eq!(first["created"], true);
        assert_eq!(first["kind"], "remind");
        assert_eq!(first["nextAt"], "2026-12-10 09:10 KST");
        // The same request replayed names the same job.
        let again = handle(&pool, &asked, remind, now(), seoul(), &deps)
            .await
            .unwrap();
        assert_eq!(again["created"], false);
        assert_eq!(again["jobId"], first["jobId"]);
        let listed = handle(
            &pool,
            &asked,
            call("list_jobs", Value::Null),
            now(),
            seoul(),
            &deps,
        )
        .await
        .unwrap();
        assert_eq!(listed["jobs"].as_array().unwrap().len(), 1);
        let job_id = first["jobId"].as_str().unwrap().to_owned();
        let cancel = call("cancel_job", json!({ "jobId": job_id }));
        handle(&pool, &asked, cancel.clone(), now(), seoul(), &deps)
            .await
            .unwrap();
        let twice = handle(&pool, &asked, cancel, now(), seoul(), &deps)
            .await
            .unwrap_err();
        assert_eq!(twice.code, "NOT_FOUND");
        // Another owner sees none of it.
        let stranger = ActorContext {
            principal: "slack:T1:U-other".into(),
            ..actor("app:2", "x")
        };
        let listed = handle(
            &pool,
            &stranger,
            call("list_jobs", Value::Null),
            now(),
            seoul(),
            &deps,
        )
        .await
        .unwrap();
        assert!(listed["jobs"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn calendar_tools_refuse_without_a_connected_calendar() {
        let pool = crate::storage::memory().await.unwrap();
        let deps = Deps::default();
        let asked = actor("app:1", "what's on today");
        let list = handle(
            &pool,
            &asked,
            call("calendar_list", Value::Null),
            now(),
            seoul(),
            &deps,
        )
        .await
        .unwrap_err();
        assert_eq!(list.code, CALENDAR_UNAVAILABLE);
        let watch = call(
            "supervisor_watch",
            json!({ "title": "meetings", "kind": "calendar", "withinMinutes": 10 }),
        );
        let refused = handle(&pool, &asked, watch, now(), seoul(), &deps)
            .await
            .unwrap_err();
        assert_eq!(refused.code, CALENDAR_UNAVAILABLE);
    }

    #[tokio::test]
    async fn calendar_list_reads_events_and_free_busy() {
        let pool = crate::storage::memory().await.unwrap();
        let (registry, _file) = ics_registry(
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:a\r\nSUMMARY:Standup\r\nDTSTART:20261210T010000Z\r\nDTEND:20261210T013000Z\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:b\r\nSUMMARY:Review\r\nDTSTART:20261210T012000Z\r\nDTEND:20261210T020000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        );
        let deps = Deps {
            calendar: Some(Arc::new(registry)),
            ..Deps::default()
        };
        let asked = actor("app:1", "what's on today");
        let events = handle(
            &pool,
            &asked,
            call("calendar_list", Value::Null),
            now(),
            seoul(),
            &deps,
        )
        .await
        .unwrap();
        let titles: Vec<&str> = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, vec!["Standup", "Review"]);
        assert_eq!(events["events"][0]["start"], "2026-12-10 10:00 KST");
        let busy = handle(
            &pool,
            &asked,
            call("calendar_list", json!({ "freeBusy": true })),
            now(),
            seoul(),
            &deps,
        )
        .await
        .unwrap();
        assert_eq!(
            busy["busy"],
            json!([{ "start": "2026-12-10 10:00 KST", "end": "2026-12-10 11:00 KST" }])
        );
    }

    #[tokio::test]
    async fn a_proposal_needs_a_writable_calendar() {
        let pool = crate::storage::memory().await.unwrap();
        let (registry, _file) = ics_registry("BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n");
        let deps = Deps {
            calendar: Some(Arc::new(registry)),
            ..Deps::default()
        };
        let propose = call(
            "calendar_propose_event",
            json!({ "title": "Dentist", "start": "2026-12-11 09:00", "end": "2026-12-11 10:00" }),
        );
        let refused = handle(
            &pool,
            &actor("app:1", "book the dentist"),
            propose,
            now(),
            seoul(),
            &deps,
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code, CALENDAR_UNAVAILABLE);
        assert!(
            refused.message.contains("no connected calendar"),
            "{}",
            refused.message
        );
    }

    /// Stores a proposal for the ICS test connection directly: the gate under test is the
    /// owner's approval, and the write itself is the provider's (refused here as read-only).
    async fn stored_proposal(pool: &SqlitePool) -> String {
        let propose = call(
            "calendar_propose_event",
            json!({ "title": "Dentist", "start": "2026-12-11 09:00", "end": "2026-12-11 10:00" }),
        );
        let mut job = tools::plan(&propose, "app:1", now(), seoul())
            .unwrap()
            .unwrap();
        job.spec["connectionId"] = json!("ics-test");
        let origin = Origin::of_actor(&actor("app:1", "book the dentist tomorrow at 9"));
        store::insert(pool, &job, &origin, now())
            .await
            .unwrap()
            .0
            .job_id
    }

    #[tokio::test]
    async fn only_a_later_owner_message_naming_the_proposal_decides_it() {
        let pool = crate::storage::memory().await.unwrap();
        let (registry, _file) = ics_registry("BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n");
        let deps = Deps {
            calendar: Some(Arc::new(registry)),
            ..Deps::default()
        };
        let id = stored_proposal(&pool).await;
        let decide = |decision: &str| {
            call(
                "calendar_decide",
                json!({ "proposalId": id, "decision": decision }),
            )
        };
        // The proposing turn itself cannot approve.
        let same = handle(
            &pool,
            &actor("app:1", &format!("ok {id}")),
            decide("approve"),
            now(),
            seoul(),
            &deps,
        )
        .await
        .unwrap_err();
        assert_eq!(same.code, APPROVAL_REQUIRED);
        // A later message that does not name it cannot either.
        let vague = handle(
            &pool,
            &actor("app:2", "sure go ahead"),
            decide("approve"),
            now(),
            seoul(),
            &deps,
        )
        .await
        .unwrap_err();
        assert_eq!(vague.code, APPROVAL_REQUIRED);
        // Named: the write is attempted once; the read-only feed refuses it and the proposal fails.
        let named = actor("app:3", &format!("approve {}", id.to_uppercase()));
        let failed = handle(&pool, &named, decide("approve"), now(), seoul(), &deps)
            .await
            .unwrap_err();
        assert_eq!(failed.code, CALENDAR_FAILED);
        let row = store::get(&pool, &id).await.unwrap().unwrap();
        assert_eq!(row.state, "failed");
        assert!(row.last_note.unwrap().starts_with("calendar write failed"));
        // A decided proposal is never written again.
        let again = handle(&pool, &named, decide("approve"), now(), seoul(), &deps)
            .await
            .unwrap_err();
        assert_eq!(again.code, INVALID);
    }

    #[tokio::test]
    async fn a_named_decline_closes_the_proposal_without_a_write() {
        let pool = crate::storage::memory().await.unwrap();
        let deps = Deps::default();
        let id = stored_proposal(&pool).await;
        let decline = call(
            "calendar_decide",
            json!({ "proposalId": id, "decision": "decline" }),
        );
        let declined = handle(
            &pool,
            &actor("app:2", &format!("no, drop {id}")),
            decline,
            now(),
            seoul(),
            &deps,
        )
        .await
        .unwrap();
        assert_eq!(declined["state"], "declined");
        assert_eq!(
            store::get(&pool, &id).await.unwrap().unwrap().state,
            "declined"
        );
    }

    #[test]
    fn the_engine_parser_routes_secretary_actions_here() {
        let parsed = crate::supervisor::work_call::parse_work_call(&json!({
            "action": "supervisor_remind",
            "payload": { "text": "tea", "inSeconds": 60 },
        }))
        .unwrap();
        assert_eq!(
            parsed,
            crate::supervisor::work_call::WorkToolCall::Secretary(SecretaryCall::Remind {
                text: "tea".into(),
                at: None,
                in_seconds: Some(60),
            })
        );
        let refused = crate::supervisor::work_call::parse_work_call(&json!({
            "action": "calendar_list",
            "payload": { "days": 90 },
        }))
        .unwrap_err();
        assert_eq!(refused.code, INVALID);
    }

    #[test]
    fn a_proposal_is_named_only_as_a_whole_word() {
        assert!(names_proposal(
            "yes cal-0a1b2c3d4e please",
            "cal-0a1b2c3d4e"
        ));
        assert!(names_proposal("CAL-0A1B2C3D4E.", "cal-0a1b2c3d4e"));
        assert!(!names_proposal("cal-0a1b2c3d4e5", "cal-0a1b2c3d4e"));
        assert!(!names_proposal("xcal-0a1b2c3d4e", "cal-0a1b2c3d4e"));
        assert!(!names_proposal("approve it", "cal-0a1b2c3d4e"));
    }
}
