//! The agent sessions engine: the agent panes of this machine (`local`), listed through
//! `AgentControl`, and of every paired host the daemon's fleet watcher follows, read from its
//! rows. `shape` is the board JSON omo-gateway served; send / interrupt / answer act on a pane
//! through `AgentControl`. `/api/agent/sessions` serves both.
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::agent_control::{AgentControl, AgentOp};
use crate::error::{HubError, Result};
use crate::running_bot::BotSlot;
use crate::supervisor::panel_contract::FleetSession;

pub const PREVIEW_CHARS: usize = 400;
const LIST_TIMEOUT: Duration = Duration::from_secs(5);

static CONTROL: BotSlot<Arc<dyn AgentControl>> = BotSlot::new();
static PAIRED: BotSlot<Arc<dyn PairedHosts>> = BotSlot::new();

pub use ferryx_hub_proto::sessions::PairedHost;

/// The paired hosts the daemon's fleet watcher follows, sessions or not, in host id order.
pub trait PairedHosts: Send + Sync {
    fn hosts(&self) -> Vec<PairedHost>;
}

/// Gives the sessions engine the hub's agent control and the paired hosts (the daemon's fleet
/// watcher), those of the generation that installs last. Without them the board is empty, as omo's was with no hosts configured.
pub fn install(control: Arc<dyn AgentControl>, paired: Arc<dyn PairedHosts>) {
    CONTROL.set(control);
    PAIRED.set(paired);
}

/// The paired hosts [`install`] gave the hub, if any.
pub fn paired() -> Option<Arc<dyn PairedHosts>> {
    PAIRED.get()
}

/// One live agent pane, read from an `agents.list` entry.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct LiveSession {
    pub session_id: String,
    pub name: Option<String>,
    pub cwd: Option<String>,
    pub state: &'static str,
    pub streaming: bool,
    pub question: Option<Value>,
    pub last_assistant: String,
}

impl LiveSession {
    pub fn from_entry(entry: &Value) -> Option<Self> {
        let session_id = entry.get("sessionId")?.as_str()?.to_owned();
        let pending = entry
            .get("pending")
            .filter(|value| !value.is_null())
            .cloned();
        let raw = entry
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        Some(Self {
            session_id,
            name: entry
                .get("agent")
                .and_then(Value::as_str)
                .map(str::to_owned),
            cwd: entry.get("cwd").and_then(Value::as_str).map(str::to_owned),
            state: board_state(raw, pending.is_some()),
            streaming: raw == "working",
            question: pending,
            last_assistant: entry
                .get("detail")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        })
    }

    /// A paired host's session, from the daemon's fleet watcher.
    pub fn from_fleet(session: &FleetSession) -> Self {
        let question = session.pending_prompt.as_ref().map(|prompt| {
            json!({
                "id": prompt.prompt_id,
                "kind": prompt.kind,
                "question": prompt.question,
                "options": prompt.options,
            })
        });
        let text = |value: &str| (!value.is_empty()).then(|| value.to_owned());
        Self {
            session_id: session.session_ref.backend_session_id().to_owned(),
            name: text(&session.agent),
            cwd: text(&session.cwd),
            state: board_state(&session.state, question.is_some()),
            streaming: session.state == "working",
            question,
            last_assistant: session
                .last_assistant_line
                .clone()
                .or_else(|| session.reason.clone())
                .unwrap_or_default(),
        }
    }
}

/// omo's board state for an agent state word.
fn board_state(raw: &str, pending: bool) -> &'static str {
    if pending {
        return "question";
    }
    match raw {
        "working" => "working",
        "blocked" => "blocked",
        _ => "idle",
    }
}

/// A host's answer: its sessions, or why it could not be listed.
pub type Snapshot = (String, std::result::Result<Vec<LiveSession>, String>);

static LAST_LOCAL: BotSlot<Vec<Snapshot>> = BotSlot::new();

/// This machine's last listed sessions, or a fresh list through `control` when `refresh` is set
/// or nothing was listed yet, followed by every paired host in `paired`.
pub async fn snapshots_on(
    control: &dyn AgentControl,
    pool: &SqlitePool,
    paired: Option<&dyn PairedHosts>,
    refresh: bool,
) -> Vec<Snapshot> {
    let cached = if refresh { None } else { LAST_LOCAL.get() };
    let mut snapshots = match cached {
        Some(local) => local,
        None => {
            let local = local_snapshots(pool, control).await;
            remember(&local);
            local
        }
    };
    snapshots.extend(paired_snapshots(paired));
    snapshots
}

/// The agent control [`install`] gave the hub, if any.
pub fn installed() -> Option<Arc<dyn AgentControl>> {
    CONTROL.get()
}

fn remember(snapshots: &[Snapshot]) {
    LAST_LOCAL.set(snapshots.to_vec());
}

/// One snapshot per paired host the fleet watcher follows, in host order. A host it lost contact
/// with is not an answer: like a hung local host, it reports why, rather than its last sessions
/// as if they were live.
fn paired_snapshots(paired: Option<&dyn PairedHosts>) -> Vec<Snapshot> {
    paired
        .map(PairedHosts::hosts)
        .unwrap_or_default()
        .into_iter()
        .map(|host| {
            let snapshot = if host.stale {
                Err(format!("host {} is unreachable", host.host_id))
            } else {
                Ok(host.sessions.iter().map(LiveSession::from_fleet).collect())
            };
            (host.host_id, snapshot)
        })
        .collect()
}

async fn local_snapshots(pool: &SqlitePool, control: &dyn AgentControl) -> Vec<Snapshot> {
    let entries =
        crate::fleet::list_persisted(control, pool, &["local".to_owned()], LIST_TIMEOUT).await;
    entries
        .into_iter()
        .map(|entry| {
            let snapshot = match entry.error {
                // A stale (hung) host is not an answer: it reports why it was not listed.
                Some(error) => Err(error),
                None => Ok(entry
                    .sessions
                    .iter()
                    .filter_map(LiveSession::from_entry)
                    .collect()),
            };
            (entry.host_id, snapshot)
        })
        .collect()
}

fn state_rank(state: &str) -> u8 {
    match state {
        "question" => 0,
        "blocked" => 1,
        "working" => 2,
        _ => 3,
    }
}

fn preview(text: &str) -> String {
    text.chars().take(PREVIEW_CHARS).collect()
}

/// The board JSON, as omo's `shape`.
pub fn shape(snapshots: &[Snapshot], now: DateTime<Utc>) -> Value {
    let mut machines = Vec::new();
    let mut rows = Vec::new();
    for (machine, snapshot) in snapshots {
        match snapshot {
            Err(error) => machines.push(json!({
                "machine": machine, "ok": false, "error": error, "session_count": 0,
            })),
            Ok(sessions) => {
                machines.push(json!({
                    "machine": machine, "ok": true, "error": null, "session_count": sessions.len(),
                }));
                for live in sessions {
                    rows.push((
                        state_rank(live.state),
                        json!({
                            "machine": machine,
                            "session_id": live.session_id,
                            "name": live.name,
                            "cwd": live.cwd,
                            "state": live.state,
                            "streaming": live.streaming,
                            "compacting": false,
                            "message_count": 0,
                            "pending_messages": 0,
                            "last_user": "",
                            "last_assistant": preview(&live.last_assistant),
                            "questions": live.question.iter().cloned().collect::<Vec<_>>(),
                            "updated_at": null,
                        }),
                    ));
                }
            }
        }
    }
    rows.sort_by_key(|(rank, _)| *rank);
    let count = |name: &str| rows.iter().filter(|(_, row)| row["state"] == name).count();
    json!({
        "collected_at": now.to_rfc3339(),
        "machines": machines,
        "counts": {
            "working": count("working"),
            "question": count("question"),
            "blocked": count("blocked"),
            "idle": count("idle"),
            "total": rows.len(),
        },
        "sessions": rows.into_iter().map(|(_, row)| row).collect::<Vec<_>>(),
    })
}

/// Which host a board action targets; a host the fleet watcher does not follow is refused.
fn target(paired: Option<&dyn PairedHosts>, machine: &str) -> Result<Option<String>> {
    if machine == "local" {
        return Ok(None);
    }
    if paired.is_some_and(|paired| paired.hosts().iter().any(|host| host.host_id == machine)) {
        Ok(Some(machine.to_owned()))
    } else {
        Err(HubError::message(format!(
            "machine {machine} was not found"
        )))
    }
}

pub async fn send_on(
    control: &dyn AgentControl,
    paired: Option<&dyn PairedHosts>,
    machine: &str,
    session_id: &str,
    text: &str,
) -> Result<Value> {
    let text = text.trim();
    if text.is_empty() {
        return Err(HubError::message("text is required"));
    }
    let host = target(paired, machine)?;
    control
        .execute(
            host.as_deref(),
            AgentOp::Send {
                session_id: session_id.to_owned(),
                text: text.to_owned(),
                request_id: Uuid::new_v4().to_string(),
                receipt: false,
            },
        )
        .await
}

pub async fn interrupt_on(
    control: &dyn AgentControl,
    paired: Option<&dyn PairedHosts>,
    machine: &str,
    session_id: &str,
) -> Result<Value> {
    let host = target(paired, machine)?;
    control
        .execute(
            host.as_deref(),
            AgentOp::Stop {
                session_id: session_id.to_owned(),
                request_id: Uuid::new_v4().to_string(),
            },
        )
        .await
}

/// The option of the pending prompt that `text` names on the card the person saw, `None` for
/// free text. A number without that card names nothing and is refused.
fn named_option(
    pending: &Value,
    text: &str,
    card: Option<&str>,
    shown: Option<&[String]>,
) -> Result<Option<usize>> {
    let labels: Vec<&str> = pending
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|option| option.get("label").and_then(Value::as_str).unwrap_or(""))
        .collect();
    let shown: Vec<&str> = match shown {
        Some(shown) if !shown.is_empty() => shown.iter().map(String::as_str).collect(),
        _ => labels.clone(),
    };
    let position = |wanted: &str| {
        labels
            .iter()
            .position(|label| label.eq_ignore_ascii_case(wanted))
    };
    let Ok(number) = text.parse::<usize>() else {
        return Ok(card.and_then(|_| position(text)));
    };
    if shown.is_empty() {
        return Ok(None);
    }
    number
        .checked_sub(1)
        .filter(|_| card.is_some())
        .and_then(|index| shown.get(index))
        .and_then(|label| position(label))
        .map(Some)
        .ok_or_else(|| {
            HubError::message(format!(
                "option {number} cannot be matched to the card; look at the terminal"
            ))
        })
}

/// Answers the pane's pending question. `request` and `revision` name the card the person saw
/// and `shown` its option labels; a number or a label picks an option of exactly that card,
/// anything else is typed as the answer.
pub async fn answer_on(
    control: &dyn AgentControl,
    paired: Option<&dyn PairedHosts>,
    machine: &str,
    session_id: &str,
    text: &str,
    request: Option<&str>,
    revision: Option<&str>,
    shown: Option<&[String]>,
) -> Result<Value> {
    let text = text.trim();
    if text.is_empty() {
        return Err(HubError::message("text is required"));
    }
    let host = target(paired, machine)?;
    let read = control
        .execute(
            host.as_deref(),
            AgentOp::Read {
                session_id: session_id.to_owned(),
            },
        )
        .await?;
    let session = read.get("session").unwrap_or(&read);
    let pending = session
        .get("pending")
        .filter(|value| !value.is_null())
        .ok_or_else(|| HubError::message("the session has no pending question"))?;
    let prompt_id = pending
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| HubError::message("the pending question has no id"))?
        .to_owned();
    let current = session
        .get("screenRevision")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if request.is_some_and(|named| named != prompt_id)
        || revision.is_some_and(|named| named != current)
    {
        return Err(HubError::message(
            "the screen changed; look at the terminal",
        ));
    }
    let answer = match named_option(pending, text, request.and(revision), shown)? {
        Some(index) => json!({"optionIndex": index}),
        None => json!({"customText": text}),
    };
    control
        .execute(
            host.as_deref(),
            AgentOp::Answer {
                session_id: session_id.to_owned(),
                prompt_id,
                screen_revision: current,
                answer,
                request_id: Uuid::new_v4().to_string(),
            },
        )
        .await
}

#[cfg(test)]
mod tests;
