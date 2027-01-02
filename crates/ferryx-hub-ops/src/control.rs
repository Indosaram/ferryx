//! Hub control socket. `stop` drops chat, cron, and HTTP tasks. The daemon and its
//! PTYs stay up. `start` is the signal to bind them again. `status` reports what is live.
//! There is no cutover, rollback or intake op: the unified supervisor is the only intake, and a
//! legacy installation is converted at startup ([`crate::supervisor::cutover`]).
use serde::Serialize;
use serde_json::{json, Value};

use crate::error::{HubError, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlOp {
    Stop,
    Start,
    Status,
    /// `ferryx hub cron approve-rerun <id>`: the owner approves one more verified rerun of a
    /// cron problem waiting on them. Reaching this socket (0600, owner-only) is the authority;
    /// no secret travels through chat.
    ApproveRerun(i64),
    Report(Box<ReportRequest>),
    ReportStatus(i64),
    ReportMutate(Box<crate::report_mutation::Request>),
    ReportAdopt(Box<crate::report_adoption::Request>),
    /// `ferryx hub cron model <id> <provider/model | --clear>`: the daemon writes the job's
    /// model override, so the lease role it alone knows decides whether this machine may
    /// write job definitions ([`crate::cron_pin::definition_refusal`]).
    CronModel {
        job: String,
        model: Option<String>,
    },
    /// `ferryx hub guard`: checks whether an agent pane's command is allowed by autonomy rules.
    GuardCheck {
        token: String,
        program: String,
        argv: Vec<String>,
        cwd: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportRequest {
    pub source: String,
    pub topic: String,
    pub salience: crate::report_gate::Salience,
    pub body: String,
    pub state: String,
    pub quote: Option<String>,
    pub sender: Option<String>,
    pub origin: Option<String>,
    pub thread: Option<String>,
    pub blocks: Option<Vec<Value>>,
    /// A producer must supply the eligibility evidence it observed, not a guessed age.
    pub blocked_reason: Option<String>,
    /// The cron run whose failure this report is about (`FERRYX_CRON_RUN_ID` of the reporting
    /// script), when the producer runs as a hub cron job.
    #[serde(default)]
    pub incident: Option<String>,
}

impl ReportRequest {
    fn report(&self) -> crate::report_gate::Report {
        let mut report = crate::report_gate::Report::new(
            uuid::Uuid::new_v4().to_string(),
            &self.source,
            &self.topic,
            self.salience,
            &self.body,
        )
        .with_state(&self.state);
        report.quote.clone_from(&self.quote);
        report.sender.clone_from(&self.sender);
        report.origin_ref.clone_from(&self.origin);
        report.thread.clone_from(&self.thread);
        report.with_incident(self.incident.clone())
    }
}

pub fn parse_control(line: &str) -> Result<ControlOp> {
    let value: Value = serde_json::from_str(line.trim())
        .map_err(|error| HubError::message(format!("hub control: {error}")))?;
    match value.get("op").and_then(Value::as_str) {
        Some("stop") => Ok(ControlOp::Stop),
        Some("start") => Ok(ControlOp::Start),
        Some("status") => Ok(ControlOp::Status),
        Some("approve_rerun") => value
            .get("problem")
            .and_then(Value::as_i64)
            .map(ControlOp::ApproveRerun)
            .ok_or_else(|| HubError::message("approve_rerun needs a numeric problem id")),
        Some("report_status") => value.get("outbox_id").and_then(Value::as_i64)
            .filter(|id| *id > 0).map(ControlOp::ReportStatus)
            .ok_or_else(|| HubError::message("report_status needs a positive outbox_id")),
        Some("cron_model") => {
            let job = value
                .get("job")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|job| !job.is_empty())
                .ok_or_else(|| HubError::message("cron_model needs a job id"))?;
            let model = match value.get("model") {
                None | Some(Value::Null) => None,
                Some(Value::String(model)) => Some(model.clone()),
                Some(_) => return Err(HubError::message("cron_model model must be a string or null")),
            };
            Ok(ControlOp::CronModel {
                job: job.to_owned(),
                model,
            })
        }
        Some("report_adopt") => {
            let mut payload = value.clone();
            if let Some(object) = payload.as_object_mut() { object.remove("op"); }
            let request: crate::report_adoption::Request = serde_json::from_value(payload)
                .map_err(|error| HubError::message(format!("invalid adoption: {error}")))?;
            request.validate()?;
            Ok(ControlOp::ReportAdopt(Box::new(request)))
        }
        Some("report_mutate") => {
            let mut payload = value.clone();
            if let Some(object) = payload.as_object_mut() { object.remove("op"); }
            let request: crate::report_mutation::Request = serde_json::from_value(payload)
                .map_err(|error| HubError::message(format!("invalid mutation: {error}")))?;
            request.validate()?;
            Ok(ControlOp::ReportMutate(Box::new(request)))
        }
        Some("report") => {
            let mut payload = value.clone();
            if let Some(object) = payload.as_object_mut() {
                object.remove("op");
            }
            let request: ReportRequest = serde_json::from_value(payload)
                .map_err(|error| HubError::message(format!("invalid report: {error}")))?;
            if [&request.source, &request.topic, &request.body, &request.state]
                .iter().any(|field| field.trim().is_empty())
                || request.blocked_reason.as_deref().is_some_and(|reason| reason.trim().is_empty())
                || request.incident.as_deref().is_some_and(|run| run.trim().is_empty())
                || request.thread.as_deref().is_some_and(|thread| thread.trim().is_empty())
                || request.blocks.as_ref().is_some_and(|blocks| blocks.is_empty() || blocks.len() > 50
                    || blocks.iter().any(|block| !block.is_object()))
            {
                return Err(HubError::message("report fields and supplied eligibility evidence must not be empty"));
            }
            Ok(ControlOp::Report(Box::new(request)))
        }
        Some("guard_check") => {
            let token = value
                .get("token")
                .and_then(Value::as_str)
                .ok_or_else(|| HubError::message("guard_check needs a token"))?
                .to_owned();
            let program = value
                .get("program")
                .and_then(Value::as_str)
                .ok_or_else(|| HubError::message("guard_check needs a program"))?
                .to_owned();
            let argv = value
                .get("argv")
                .and_then(Value::as_array)
                .ok_or_else(|| HubError::message("guard_check needs an argv array"))?
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| HubError::message("guard_check argv must be strings"))
                })
                .collect::<Result<Vec<String>>>()?;
            let cwd = value
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Ok(ControlOp::GuardCheck {
                token,
                program,
                argv,
                cwd,
            })
        }
        _ => Err(HubError::message(
            "hub control expected stop, start, status, approve_rerun, cron_model, report, report_status, report_mutate, or report_adopt",
        )),
    }
}

pub fn control_socket(home: &std::path::Path) -> std::path::PathBuf {
    crate::supervisor_home::supervisor_home_in(
        home,
        &crate::supervisor_home::SupervisorId::default(),
    )
    .join("control.sock")
}

/// `hub stop` writes `hub_stopped = 1` and `hub start` writes `hub_stopped = 0`.
/// A hub database with neither is a fresh install. It stays stopped too, because the
/// hub uses the Slack tokens omo-gateway used and would otherwise open a second
/// Socket Mode connection next to a running omo-gateway. Only an explicit `hub start`
/// (the cutover script sends one after omo is unloaded) or `FERRYX_HUB=on` opens it.
pub async fn mark_stopped(pool: &sqlx::SqlitePool) -> Result<()> {
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES('hub_stopped', '1')
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .execute(pool)
    .await?;
    // The next start's self-check compares its job count with this one.
    crate::control_state::record_job_count(pool).await?;
    Ok(())
}

pub async fn clear_stopped(pool: &sqlx::SqlitePool) -> Result<()> {
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES('hub_stopped', '0')
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// The owner pauses (`true`) or resumes (`false`) every supervisor action at once. The flag
/// is the hub's, not a lane's: recovery and answers read it ([`is_paused`]) before they act,
/// and it survives a restart. It never stops the hub or touches a PTY.
pub use crate::control_state::{is_paused, is_stopped, set_paused, stopped_by_owner};

pub fn control_line(op: ControlOp) -> String {
    match op {
        ControlOp::Stop => "{\"op\":\"stop\"}\n".to_owned(),
        ControlOp::Start => "{\"op\":\"start\"}\n".to_owned(),
        ControlOp::Status => "{\"op\":\"status\"}\n".to_owned(),
        ControlOp::ApproveRerun(problem) => {
            format!("{}\n", json!({"op": "approve_rerun", "problem": problem}))
        }
        ControlOp::ReportStatus(id) => {
            format!("{}\n", json!({"op":"report_status", "outbox_id":id}))
        }
        ControlOp::CronModel { job, model } => {
            format!(
                "{}\n",
                json!({"op": "cron_model", "job": job, "model": model})
            )
        }
        ControlOp::ReportAdopt(request) => {
            let mut value = json!(request);
            value["op"] = json!("report_adopt");
            format!("{value}\n")
        }
        ControlOp::ReportMutate(request) => {
            let mut value = json!(request);
            value["op"] = json!("report_mutate");
            format!("{value}\n")
        }
        ControlOp::Report(request) => {
            let mut value = json!(request);
            value["op"] = json!("report");
            format!("{value}\n")
        }
        ControlOp::GuardCheck {
            token,
            program,
            argv,
            cwd,
        } => {
            format!(
                "{}\n",
                json!({
                    "op": "guard_check",
                    "token": token,
                    "program": program,
                    "argv": argv,
                    "cwd": cwd,
                })
            )
        }
    }
}

/// Admission is durable even when Slack is unavailable; the normal outbox worker delivers it.
pub async fn report_reply(
    pool: &sqlx::SqlitePool,
    session: &str,
    request: &ReportRequest,
) -> Value {
    match queue_report(pool, session, request).await {
        Ok((decision, outbox)) => json!({"status":"ok", "op":"report",
            "decision":decision.as_str(), "outbox_id":outbox}),
        Err(error) => json!({"status":"failed", "op":"report", "error":error.to_string()}),
    }
}

/// Reads a delivery receipt without resubmitting or posting the report. `uncertain` means a
/// post may have reached Slack without a recorded outcome (a timeout, or a sender that died
/// mid-post); the hub never retries it on its own, so a producer must not resubmit it either.
pub async fn report_status_reply(pool: &sqlx::SqlitePool, id: i64) -> Value {
    type Row = (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<String>,
        i64,
        Option<String>,
    );
    let row = sqlx::query_as::<_, Row>(
        "SELECT delivered_at, cancelled_at, posted_channel, posted_ts, send_uncertain_at,
                send_uncertain_error, send_inflight, send_claim_until, send_chunks_done, send_chunks_json
           FROM chat_outbox WHERE id = ?")
            .bind(id).fetch_optional(pool).await;
    match row {
        Ok(Some((
            delivered,
            cancelled,
            channel,
            ts,
            uncertain_at,
            uncertain_error,
            inflight,
            claim_until,
            chunks_done,
            chunks,
        ))) => {
            // A live claim is pending, not a final unknown; see report_mutation::statuses.
            let mutations = match crate::report_mutation::statuses(pool, id).await {
                Ok(rows) => rows,
                Err(error) => {
                    return json!({"status":"failed","op":"report_status","error":error.to_string()})
                }
            };
            // A sender that is still inside its lease is posting now; past it, nobody recorded
            // the outcome of the chunk it was posting.
            let abandoned = inflight.is_some()
                && claim_until
                    .as_deref()
                    .and_then(|until| chrono::DateTime::parse_from_rfc3339(until).ok())
                    .is_none_or(|until| until <= chrono::Utc::now());
            let delivery = if cancelled.is_some() {
                "cancelled"
            } else if delivered.is_some() {
                "delivered"
            } else if uncertain_at.is_some() || abandoned {
                "uncertain"
            } else {
                "pending"
            };
            let chunks_total = chunks
                .as_deref()
                .and_then(|chunks| serde_json::from_str::<Vec<Value>>(chunks).ok())
                .map(|chunks| chunks.len());
            json!({"status":"ok", "op":"report_status", "outbox_id":id,
                "delivery":delivery, "channel":channel, "ts":ts,"mutations":mutations,
                "chunks_posted":chunks_done, "chunks_total":chunks_total,
                "uncertain_since":uncertain_at, "uncertain_error":uncertain_error})
        }
        Ok(None) => {
            json!({"status":"failed", "op":"report_status", "code":"not_found", "outbox_id":id})
        }
        Err(error) => json!({"status":"failed", "op":"report_status", "error":error.to_string()}),
    }
}

async fn queue_report(
    pool: &sqlx::SqlitePool,
    session: &str,
    request: &ReportRequest,
) -> Result<(crate::report_gate::Decision, Option<i64>)> {
    use crate::storage::WriteTx;
    let destination = if let Some(thread) = &request.thread {
        let mut key = crate::chat::session::SessionKey::from_storage_key(session)
            .map_err(|error| HubError::message(error.to_string()))?;
        key.thread_id = Some(thread.clone());
        key.storage_key()
    } else {
        session.to_owned()
    };
    let mut tx = pool.begin_write().await?;
    let report = request.report();
    let text = match report.quote.as_deref() {
        Some(quote) => format!("{}\n\n{}", report.body, quote),
        None => report.body.clone(),
    };
    let mut result = match &request.blocks {
        Some(blocks) => {
            crate::report_gate::queue_card_in(
                &mut tx,
                &destination,
                &report,
                request.blocked_reason.is_some(),
                &text,
                blocks,
            )
            .await?
        }
        None => {
            crate::report_gate::queue_delivery_in(
                &mut tx,
                &destination,
                &report,
                request.blocked_reason.is_some(),
                &text,
                None,
            )
            .await?
        }
    };
    if result.0 == crate::report_gate::Decision::Duplicate {
        result.1 = sqlx::query_scalar(
            "SELECT o.id FROM chat_outbox o JOIN report_delivery_parts p ON p.outbox_id = o.id
             WHERE o.session_key = ? AND o.cancelled_at IS NULL
               AND json_extract(p.report_json, '$.source') = ?
               AND json_extract(p.report_json, '$.topic_key') = ?
               AND json_extract(p.report_json, '$.state_hash') = ?
             ORDER BY o.id DESC LIMIT 1",
        )
        .bind(&destination)
        .bind(&report.source)
        .bind(&report.topic_key)
        .bind(&report.state_hash)
        .fetch_optional(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(result)
}

/// The control reply to `approve_rerun`. The rerun itself runs in the background and reports
/// to the owner like any remediation outcome.
pub async fn approve_rerun_reply(problem: i64) -> String {
    let reply = match crate::cron_remediate::owner_approve(problem).await {
        Ok(()) => {
            json!({"status": "ok", "op": "approve_rerun", "problem": problem, "rerun": "started"})
        }
        Err(error) => {
            json!({"status": "failed", "op": "approve_rerun", "problem": problem, "error": error.to_string()})
        }
    };
    format!("{reply}\n")
}

/// What the daemon knows about its own hub tasks. The control socket fills it in.
#[derive(Debug, Clone, Default)]
pub struct LiveHub {
    /// A generation of chat, cron, and HTTP tasks is spawned.
    pub running: bool,
    pub http_addr: String,
    /// The HTTP listener is bound right now.
    pub http_bound: bool,
    /// Every messenger's status entry ([`crate::chat::adapter::health_of_all`]).
    pub channels: std::collections::BTreeMap<String, crate::chat::adapter::ChannelHealth>,
    pub version: String,
    /// The supervisor lease as this daemon sees it; `None` from a caller without one.
    pub lease: Option<LiveLease>,
}

/// This daemon's supervisor lease role, as reported on the wire.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LeaseRole {
    /// Runs the hub (a leased holder, a provisional offline hub, or no lease client at all).
    #[default]
    Holder,
    /// Another machine (or an unknown one) holds the lease; this hub stays off.
    Standby,
    /// The relay cannot arbitrate; the hub stays off.
    Unleased,
}

/// Why a standby would not take the supervisor over now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromotionBlock {
    pub code: String,
    pub message: String,
}

/// An open goal of this machine's archived supervisor the owner may adopt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdoptableGoal {
    pub goal_id: String,
    pub title: String,
    pub supervisor_id: String,
    pub from_machine: String,
}

/// A host the holder could not push its fence to (`host: None` is this machine's daemon).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnreachableHost {
    pub host: Option<String>,
    pub reason: String,
}

/// The supervisor lease fields of `status` (`supervisor_lease`) and of the snapshot's `hub`
/// object, camelCase on the wire. Ids, labels and counts only: no token or secret.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveLease {
    pub role: LeaseRole,
    pub holder_machine_id: Option<String>,
    pub holder_label: Option<String>,
    pub holder_paired: bool,
    /// The lease fence term this machine knows (0: none known, or an unleased hub).
    pub fence: u64,
    /// Seconds until this holder's grant runs out unless renewed (0: no expiring grant held).
    pub lease_expires_in: u64,
    /// Filled by the checkpoint replication code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<String>,
    /// Filled by the checkpoint replication code (seconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_age: Option<u64>,
    /// Filled by the auto-promotion code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub promotion_block_reason: Option<PromotionBlock>,
    /// Why this holder runs no hub, or runs without the last state its previous machine reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub takeover_problem: Option<PromotionBlock>,
    /// Filled by the archived-goal adoption code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adoptable: Option<Vec<AdoptableGoal>>,
    /// The chat tokens this machine's bot may not use now, each with why.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub chat_problems: Vec<PromotionBlock>,
    pub observe_dropped: u64,
    pub unmapped_hosts: Vec<String>,
    pub unreachable_hosts: Vec<UnreachableHost>,
    /// Account machines the relay has not seen speak the lease protocol (labels, or a count of
    /// unnamed ones). Each would run a supervisor of its own beside the holder's.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub machines_without_lease: Vec<String>,
    /// A standby that has known no holder for longer than the lease TTL.
    #[serde(skip)]
    pub no_holder_past_ttl: bool,
    /// Why no relay can arbitrate this enrolled machine's lease (e.g. `RELAY_MODE_OFF`); the
    /// hub holds standby (or runs provisionally) until one can.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_unavailable: Option<PromotionBlock>,
    /// Why the owner's "resume" cannot start this standby's scheduled jobs again, and what to do.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jobs_stopped: Option<String>,
}

impl LiveLease {
    fn standby(&self) -> bool {
        self.role == LeaseRole::Standby
    }

    /// The holder a standby knows by name: its label, else its machine id.
    pub fn known_holder(&self) -> Option<String> {
        self.holder_label
            .clone()
            .or_else(|| self.holder_machine_id.clone())
    }

    /// The plain-text hint `hub status` prints on standby, naming the holder.
    fn status_hint(&self) -> Option<String> {
        if !self.standby() {
            return None;
        }
        let holder = match (&self.holder_label, &self.holder_machine_id) {
            (Some(label), Some(id)) => format!("{label} ({id})"),
            (Some(label), None) => label.clone(),
            (None, Some(id)) => id.clone(),
            (None, None) => "no known machine".to_owned(),
        };
        Some(format!(
            "standby: the supervisor runs on {holder}; this machine's hub stays off while it holds the lease"
        ))
    }
}

/// Host ids an imported checkpoint could not scope to a machine (`unmapped:<id>`), sorted.
pub async fn unmapped_hosts(pool: &sqlx::SqlitePool) -> Vec<String> {
    use crate::archive::{HOST_ID_TABLES, UNMAPPED_HOST_PREFIX};
    let mut hosts = std::collections::BTreeSet::new();
    for table in HOST_ID_TABLES {
        let columns: i64 =
            sqlx::query_scalar("SELECT count(*) FROM pragma_table_info(?) WHERE name = 'host_id'")
                .bind(*table)
                .fetch_one(pool)
                .await
                .unwrap_or(0);
        if columns == 0 {
            continue;
        }
        let found: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT DISTINCT host_id FROM {table} WHERE substr(host_id, 1, ?) = ?"
        ))
        .bind(UNMAPPED_HOST_PREFIX.len() as i64)
        .bind(UNMAPPED_HOST_PREFIX)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        hosts.extend(found);
    }
    hosts.into_iter().collect()
}

/// The messengers this build can use, as hub status and the app's panel list them:
/// `[{"id", "buttons", "maxText"}]`.
pub fn messengers() -> Value {
    crate::chat::adapter::available()
        .map(|adapter| {
            let abilities = adapter.abilities();
            json!({
                "id": adapter.id(),
                "buttons": abilities.buttons,
                "maxText": abilities.max_text,
            })
        })
        .collect()
}

/// The `status` reply. Counts and states only: no tokens, message text, or watcher stderr.
/// `healthy` is false when the hub is stopped, HTTP is not bound, a configured Slack app has
/// no open socket, an inbox watcher's last run failed, or cron jobs from before machine pinning
/// have waited past [`crate::cron_pin::UNSETTLED_GRACE`] for their machine; each reason is in
/// `problems`. A
/// standby's stopped hub is healthy, unless it has known no holder for longer than the TTL.
/// `warnings` are informational and never affect `healthy` (account machines without lease
/// support: a sleeping peer or a restarted relay can list one that is fine).
/// The supervisor core is this process's as [`crate::supervisor::setup::CoreReading::current`]
/// sees it; see [`status_report_with`].
pub async fn status_report(pool: &sqlx::SqlitePool, live: &LiveHub) -> Value {
    let core = crate::supervisor::setup::CoreReading::current().await;
    status_report_with(pool, live, &core).await
}

/// [`status_report`] with the supervisor core given. Supervisor setup is a problem once an
/// owner identity exists and the core cannot do its work (unavailable, needs a sign-in or a
/// model), or when the last runtime install failed. A core that has not started yet, and a
/// computer where no core can run, leave `healthy` alone, as does a standby, whose core runs
/// on the lease holder.
pub async fn status_report_with(
    pool: &sqlx::SqlitePool,
    live: &LiveHub,
    core: &crate::supervisor::setup::CoreReading,
) -> Value {
    let mut problems = Vec::new();
    let mut warnings = Vec::new();
    warnings.extend(crate::supervisor::command_guard::gap());
    let stopped_flag = is_stopped(pool).await.unwrap_or(true);
    let standby = live.lease.as_ref().is_some_and(LiveLease::standby);
    if !live.running && !standby {
        problems.push("hub tasks are not running".to_owned());
    }
    if standby
        && live
            .lease
            .as_ref()
            .is_some_and(|lease| lease.no_holder_past_ttl)
    {
        problems.push("no supervisor holds the lease".to_owned());
    }
    if let Some(lease) = live
        .lease
        .as_ref()
        .filter(|lease| !lease.machines_without_lease.is_empty())
    {
        warnings.push(format!(
            "machines without lease support: {}",
            lease.machines_without_lease.join(", ")
        ));
    }
    if let Some(reason) = live
        .lease
        .as_ref()
        .and_then(|lease| lease.lease_unavailable.as_ref())
    {
        problems.push(format!("lease unavailable: {}", reason.message));
    }
    if let Some(why) = live
        .lease
        .as_ref()
        .and_then(|lease| lease.jobs_stopped.as_ref())
    {
        warnings.push(format!(
            "this computer's scheduled jobs stay stopped: {why}"
        ));
    }
    problems.extend(
        crate::chat_gate::gate()
            .current(crate::config::configured_secret)
            .into_iter()
            .map(|reason| reason.message),
    );
    if live.running && !live.http_bound {
        problems.push(format!("http {} is not bound", live.http_addr));
    }
    for health in live.channels.values() {
        problems.extend(health.problems.iter().cloned());
        warnings.extend(health.warnings.iter().cloned());
    }
    let (jobs, enabled): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN enabled = 1 THEN 1 ELSE 0 END), 0) FROM scheduled_jobs",
    )
    .fetch_one(pool)
    .await
    .unwrap_or((0, 0));
    // Rows from before pinning that no relay-granted lease settled run on no machine; a relay
    // without lease support never settles them, so past the grace the owner must re-pin them.
    let unsettled = crate::cron_pin::unsettled(pool).await.ok().flatten();
    if let Some((count, age)) = unsettled {
        let (problem, line) = crate::cron_pin::unsettled_line(count, age);
        if problem {
            problems.push(line);
        } else {
            warnings.push(line);
        }
    }
    // A standby that has not merged a fresh holder checkpoint since it started (or a machine
    // the relay has not confirmed yet) claims none of its jobs: one may have been re-pinned
    // away while it was offline.
    let claim_hold = crate::cron_pin::claim_hold();
    if let Some(hold) = claim_hold {
        warnings.push(format!("cron claims no job yet: {hold}"));
    }
    let definitions_stale = crate::cron_pin::definitions_stale();
    if let Some(stale) = &definitions_stale {
        warnings.push(format!(
            "cron runs this machine's jobs on definitions that may be stale: {stale}"
        ));
    }
    let watchers: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT source, status, updated_at FROM inbox_watcher_health ORDER BY source",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    for (source, status, _) in &watchers {
        if live.running && matches!(status.as_str(), "failed" | "auth_failed") {
            problems.push(format!("inbox watcher {source} {status}"));
        }
    }
    // A standby's job table is not the one that runs: the holder's is. Zero would read as "no
    // jobs", so the block says standby and names the holder instead of counting.
    let cron = if standby {
        let holder = live.lease.as_ref().and_then(LiveLease::known_holder);
        json!({"jobs": null, "enabled": null, "standby": true, "holder": holder})
    } else {
        json!({
            "jobs": jobs,
            "enabled": enabled,
            "unsettled": unsettled.map(|(count, _)| count),
            "claim_hold": claim_hold,
            "definitions_stale": definitions_stale,
        })
    };
    let notify = crate::sessions::watch::effective_notify_mode(pool)
        .await
        .map(|mode| mode.as_str())
        .unwrap_or("actionable");
    let status_hint = live.lease.as_ref().and_then(LiveLease::status_hint);
    // The last seven UTC days of supervisor measurements: a compact table for a person and the
    // daily rows for anything that reads this reply. A rollup failure leaves the block null and
    // never changes `healthy`.
    let measurements = crate::supervisor::measurements::health_summary(pool)
        .await
        .ok();
    let setup = crate::supervisor::setup::setup_status(pool, core.clone())
        .await
        .ok();
    // Goals that cannot launch fail `--check` whatever else the core says: the work is not
    // running.
    if let Ok(Some(fault)) = crate::supervisor::setup::goal_launch_fault(pool).await {
        problems.push(fault.message);
    }
    if let Some(setup) = setup.as_ref().filter(|_| !standby) {
        use crate::supervisor::setup::NextAction;
        let blocked = matches!(
            setup.next_action,
            NextAction::SignIn | NextAction::FixCore | NextAction::ChooseModel
        );
        if blocked && setup.owner.is_some() {
            let why = setup
                .core
                .reason
                .as_deref()
                .unwrap_or("no model is chosen for it");
            problems.push(format!("the supervisor core is not ready: {why}"));
        }
    }
    let judge_breakers = crate::judge::open_purpose_breakers(pool)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "judge breakers unavailable for hub status");
            Vec::new()
        });
    // Per-role model health of the supervisor engine, read from its recorded calls. A failing
    // role is a warning and makes `supervisorHealthy` false; it never changes `healthy`.
    let roles = crate::supervisor::role_health::roles(pool)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "supervisor role health unavailable for hub status");
            Vec::new()
        });
    for role in roles.iter().filter(|role| role.failing()) {
        warnings.push(format!(
            "{}: supervisor role {} model calls are failing since {} ({} in a row, last {})",
            crate::supervisor::role_health::ROLE_FAILING,
            role.role,
            role.failing_since.as_deref().unwrap_or("-"),
            role.consecutive_failures,
            role.last_error.as_deref().unwrap_or("-"),
        ));
    }
    let undeliverable: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM chat_outbox
          WHERE failed_at IS NOT NULL AND julianday(failed_at) > julianday('now', '-1 day')",
    )
    .fetch_one(pool)
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(%error, "undeliverable messages unavailable for hub status");
        0
    });
    if undeliverable > 0 {
        warnings.push(format!(
            "OUTBOX_UNDELIVERABLE: {undeliverable} message(s) of the last day could not be delivered; the outbox keeps their text and the reason"
        ));
    }
    let roles_healthy = !roles
        .iter()
        .any(crate::supervisor::role_health::RoleHealth::failing);
    let owner_memory = crate::supervisor::owner_memory::summary(pool).await.ok();
    let mut report = json!({
        "status": "ok",
        "op": "status",
        "version": live.version,
        "running": live.running,
        "stopped_flag": stopped_flag,
        "healthy": problems.is_empty(),
        // The supervisor engine's own health, apart from the hub process above: a degraded
        // engine leaves `healthy` and `--check` alone and is named here.
        "supervisorHealthy": roles_healthy && setup.as_ref().is_none_or(|setup| setup.supervisor_healthy),
        "problems": problems,
        "warnings": warnings,
        "http": {"addr": live.http_addr, "bound": live.http_bound},
        "messengers": messengers(),
        "cron": cron,
        "notify_mode": notify,
        "supervisor_intake": setup.as_ref().map(|setup| &setup.intake),
        "supervisor_setup": setup.as_ref().map(|setup| json!({
            "core": setup.core,
            "core_model": setup.core_model,
            "next_action": setup.next_action,
            "fault": setup.fault.as_ref().map(|fault| fault.code.clone()),
            "identity": setup.owner.is_some(),
            "intake": "unified",
        })),
        "inbox_watchers": watchers
            .iter()
            .map(|(source, status, updated_at)| json!({"source": source, "status": status, "updated_at": updated_at}))
            .collect::<Vec<_>>(),
        "supervisor_lease": live.lease,
        "supervisor_measurements": measurements,
        // Open judge purpose breakers: logged, never sent to the owner chat, so listed here.
        "judgeBreakers": judge_breakers,
        // Model health per supervisor role (`ok`, `failing`, `idle`), with the last error and
        // since when; logged once on each transition, never sent to the owner chat.
        "supervisorRoles": roles,
        // Hub-side owner memory: rows per kind, queued owner messages and the last digest.
        "ownerMemory": owner_memory,
        "status_hint": status_hint,
    });
    // One entry per messenger, under its id.
    for (id, health) in &live.channels {
        let mut entry = health.state.clone();
        entry.insert("configured".to_owned(), health.configured.into());
        report[id.as_str()] = Value::Object(entry);
    }
    report
}

/// Whether a control reply is `"status":"ok"`. A failed stop or start must not look like one.
pub fn reply_ok(reply: &str) -> bool {
    serde_json::from_str::<Value>(reply.trim())
        .ok()
        .and_then(|value| {
            value
                .get("status")
                .and_then(Value::as_str)
                .map(|s| s == "ok")
        })
        .unwrap_or(false)
}

/// Whether a `status` reply says the hub is healthy.
pub fn reply_healthy(reply: &str) -> bool {
    reply_ok(reply)
        && serde_json::from_str::<Value>(reply.trim())
            .ok()
            .and_then(|value| value.get("healthy").and_then(Value::as_bool))
            .unwrap_or(false)
}

/// The `status_hint` of a `status` reply, when it has one (a standby naming the holder).
pub fn reply_status_hint(reply: &str) -> Option<String> {
    serde_json::from_str::<Value>(reply.trim())
        .ok()?
        .get("status_hint")?
        .as_str()
        .map(str::to_owned)
}

/// The informational `warnings` lines of a `status` reply; empty for any other reply.
pub fn reply_warnings(reply: &str) -> Vec<String> {
    serde_json::from_str::<Value>(reply.trim())
        .ok()
        .and_then(|value| {
            value
                .get("warnings")
                .and_then(Value::as_array)
                .map(|lines| {
                    lines
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
        })
        .unwrap_or_default()
}

#[cfg(any(unix, windows))]
const CONTROL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Writes one control line and reads the reply. The daemon process is not signaled.
#[cfg(unix)]
pub async fn send_control(path: &std::path::Path, op: ControlOp) -> Result<String> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let mut stream = tokio::net::UnixStream::connect(path)
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    stream
        .write_all(control_line(op).as_bytes())
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    let mut reader = tokio::io::BufReader::new(stream);
    let mut response = String::new();
    tokio::time::timeout(CONTROL_TIMEOUT, reader.read_line(&mut response))
        .await
        .map_err(|_| HubError::message("hub control timed out"))?
        .map_err(|error| HubError::message(error.to_string()))?;
    Ok(response)
}

/// Writes one control line over the current user's Windows control named pipe and reads the reply.
/// The daemon process is not signaled.
#[cfg(windows)]
pub async fn send_control(path: &std::path::Path, op: ControlOp) -> Result<String> {
    let path = path.to_path_buf();
    let line = control_line(op);
    crate::running_bot::spawn_blocking(move || {
        crate::supervisor::command_guard::windows::exchange(&path, &line, CONTROL_TIMEOUT)
    })
    .await
    .map_err(|error| HubError::message(format!("hub control task failed: {error}")))?
    .map_err(|error| {
        if error.kind() == std::io::ErrorKind::TimedOut {
            HubError::message("hub control timed out")
        } else {
            HubError::message(error.to_string())
        }
    })
}

#[cfg(all(test, windows))]
mod windows_control_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn send_control_round_trips_over_windows_control_pipe() {
        let dir =
            std::env::temp_dir().join(format!("hub-win-control-{}", uuid::Uuid::new_v4().simple()));
        let socket = dir.join("control.sock");
        let pipe = crate::supervisor::command_guard::windows::ControlPipe::new(&socket).unwrap();
        let mut server = pipe.instance(true).unwrap();
        let server_task = crate::running_bot::spawn(async move {
            server.connect().await.unwrap();
            let mut reader = tokio::io::BufReader::new(server);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let mut stream = reader.into_inner();
            stream
                .write_all(b"{\"status\":\"ok\",\"op\":\"status\",\"running\":true}\n")
                .await
                .unwrap();
            let mut eof = [0u8; 1];
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut eof).await;
            line
        });

        let reply = send_control(&socket, ControlOp::Status).await.unwrap();
        assert!(reply_ok(&reply), "{reply}");
        let received = server_task.await.unwrap();
        assert_eq!(received.trim(), "{\"op\":\"status\"}");
    }
}
