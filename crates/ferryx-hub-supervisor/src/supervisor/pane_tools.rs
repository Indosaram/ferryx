//! The supervisor tools of a long-lived pane session (plan todo 8).
//!
//! - **Credential.** Each session has one credential. The hub database keeps only its SHA-256
//!   (`supervisor_pane_credentials`), so it stays valid after a hub restart; [`PaneTools::issue`]
//!   replaces it (a daemon handover, [`end_generation`], and [`PaneTools::stop`] do). The value is
//!   written to a private file (0600, on Windows an ACL of the user alone) that the pane's MCP
//!   entry or CLI form names ([`core_tools::file_tools`]): it never reaches an argument list, an
//!   environment, a log or a transcript.
//! - **Turn.** The router opens a turn when the pane reports a message typed
//!   ([`PaneTools::open_turn`]) and closes it exactly once ([`PaneTools::close_turn`]) on its turn
//!   result, Stop, pane or agent exit, lease loss or an outcome that cannot be known. A turn is a
//!   [`TurnRegistry`] turn with the message's [`Requester`], keyed by the message request id; its
//!   record is the reply record. Between turns every call is refused. A turn a previous hub left
//!   open is closed as unknown when the next one starts, and reopened only on evidence that the
//!   message still runs ([`OpenTurn::resumes`]).
//! - **Grants.** Decided at each call from the requester ([`PaneTools::authorize`]): the owner gets
//!   every tool in his own sessions; in a shared channel everybody, the owner included, gets the
//!   channel's [`MEMBER_TOOLS`]; another person admitted now gets [`MEMBER_TOOLS`] for the work of
//!   this session;
//!   webhook text gets none; a person no longer admitted gets a refusal. The supervisor never
//!   approves for itself ([`PaneWorkTools`]).
//!
//! A process the agent left running in the pane can still call a tool while a later turn is
//! live, with that turn's rights: it runs as the same user, reads the same file and reaches the
//! hub through the same pane, so the hub cannot tell it from the agent. It can never act between
//! turns, with rights beyond the live turn's requester, or unrecorded: every call is made under
//! the live message's request id.
use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::admission::{self, AdmissionError};
use super::app_work::{live_turn_channel, AppTurnGuard, AppWorkTools, OpenGoal, OwnerChannel};
use super::core_tools::{self, Grants, IssuedTools, Registry};
use super::message_answers;
use super::panel_contract::SessionRef;
use super::turns::{Requester, TurnRecord};
use super::{ChannelProvider, SupervisorRuntime};
use crate::autonomy::{resolve_item, Resolution};
use crate::secretary::SecretaryCall;
use crate::supervisor::memory::MemoryCall;
use crate::supervisor::scope::ConversationScope;
use crate::supervisor::session_tools::SessionTools;
use crate::supervisor::work_call::{
    WorkToolCall, WorkToolHandler, WorkToolRejection, WorkToolRequest,
};

/// The channel key prefix of a pane session's scope.
pub const CHANNEL_PREFIX: &str = "pane:";

/// What a person other than the owner may do in a pane session: order work, steer it, stop it
/// and read its state, all only for the work of that session.
pub const MEMBER_TOOLS: &[&str] = &[
    "supervisor_submit",
    "supervisor_submit_plan",
    "supervisor_status",
    "supervisor_correct",
    "supervisor_cancel",
];

/// What a turn answering hub events (lane events, worker and job results, wakes, notices) may
/// call: reads and status, a submit that admission holds for the owner (origin/main's
/// `hub_event_tool`) and the goal verdict Ferryx asked of that turn. Its text is never the owner's
/// words, whoever ordered the work.
pub const HUB_EVENT_TOOLS: &[&str] = &[
    "supervisor_submit",
    "supervisor_submit_plan",
    "supervisor_status",
    "supervisor_list_sessions",
    "supervisor_read_session",
    "supervisor_goal_verdict",
    "action_item_resolve",
];

/// The action item is unknown or already closed.
pub const PANE_ACTION_ITEM_NOT_FOUND: &str = "ACTION_ITEM_NOT_FOUND";

/// A call between turns, or of a turn that is not this session's.
pub const PANE_NO_TURN: &str = "SUPERVISOR_WORK_SCOPE";
/// The session has no credential.
pub const PANE_SESSION_UNKNOWN: &str = "SUPERVISOR_SESSION_UNKNOWN";
/// The session already has an open turn.
pub const PANE_TURN_OPEN: &str = "SUPERVISOR_TURN_OPEN";
/// The message already had a turn.
pub const PANE_TURN_SEEN: &str = "SUPERVISOR_TURN_SEEN";
/// A reopen without a turn closed as unknown for the same session and person.
pub const PANE_TURN_NOT_RESUMABLE: &str = "SUPERVISOR_TURN_NOT_RESUMABLE";
/// The person the turn answers is no longer admitted.
pub const PANE_NOT_ADMITTED: &str = "SUPERVISOR_NOT_ADMITTED";
/// The work belongs to another session, or to none.
pub const PANE_NOT_THIS_SESSION: &str = "SUPERVISOR_NOT_THIS_SESSION";
/// The supervisor would approve its own request.
pub const PANE_SELF_APPROVAL: &str = "SUPERVISOR_SELF_APPROVAL";
/// The credential file was not written.
pub const PANE_CREDENTIAL_WRITE: &str = "SUPERVISOR_CREDENTIAL_WRITE";
/// This computer does not hold the supervisor lease.
pub const PANE_LEASE_LOST: &str = "SUPERVISOR_LEASE_LOST";

/// What the hub's log names a pane session's credential holder.
const ACTOR: &str = "pane-session";

const NOW: &str = "strftime('%Y-%m-%dT%H:%M:%fZ','now')";

/// The scope of the pane session `session` (`default`, or the shared channel it serves).
pub fn session_scope(session: &str) -> ConversationScope {
    ConversationScope {
        project_id: None,
        channel_key: format!("{CHANNEL_PREFIX}{session}"),
    }
}

/// The session of a pane session scope.
pub fn session_of(scope: &ConversationScope) -> Option<&str> {
    scope
        .project_id
        .is_none()
        .then(|| scope.channel_key.strip_prefix(CHANNEL_PREFIX))
        .flatten()
}

/// How a turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnEnd {
    /// The turn result arrived and the turn completed.
    Completed,
    /// The turn result arrived and the turn failed.
    Failed,
    Stopped,
    PaneExited,
    AgentExited,
    LeaseLost,
    /// Nobody can know how it ended (a hub restart, a hub generation that ended under it).
    Unknown,
}

impl TurnEnd {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::PaneExited => "pane_exited",
            Self::AgentExited => "agent_exited",
            Self::LeaseLost => "lease_lost",
            Self::Unknown => "unknown",
        }
    }
}

/// One message the router accepted for a pane session.
pub struct OpenTurn<'a> {
    pub session: &'a str,
    /// The message request id: the key of the queue row, turn, usage row and task origin.
    pub request_id: &'a str,
    pub requester: Requester,
    /// The surface the message came from.
    pub adapter: ChannelProvider,
    /// The message as its sender wrote it.
    pub text: &'a str,
    /// The daemon's request-id registry reports this message still running in the pane: a turn
    /// closed as unknown (by a hub restart) for the same session and person is reopened.
    pub resumes: bool,
    /// The message is the hub's own (lane events, worker and job results, wakes): the turn gets
    /// at most [`HUB_EVENT_TOOLS`] of its requester's tools and its text is not owner-authored,
    /// so a submit waits for the owner.
    pub hub_event: bool,
    /// The binding of the messenger chat and thread the message came from: the goals the turn
    /// submits report back there (R-2). `None` for an app origin.
    pub binding_id: Option<String>,
}

/// A closed turn: what the reply is rendered from.
#[derive(Debug)]
pub struct ClosedTurn {
    pub request_id: String,
    pub requester: Requester,
    pub end: TurnEnd,
    pub record: TurnRecord,
}

/// A turn a previous hub left open, closed as unknown by the next start.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ReconciledTurn {
    pub request_id: String,
    pub session: String,
}

/// The message and person a piece of work a pane session submitted came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkOrigin {
    pub session: String,
    pub request_id: String,
    pub requester: Requester,
}

/// Whether a person other than the owner is admitted to talk to the supervisor right now.
pub type Admits = Arc<dyn Fn(&str) -> bool + Send + Sync>;

struct Live {
    request_id: String,
    scope: ConversationScope,
    requester: Requester,
    /// Never the owner's rights, even for his own message: a turn of a shared channel.
    member_only: bool,
    /// A turn answering hub events ([`OpenTurn::hub_event`]).
    hub_event: bool,
    guard: AppTurnGuard,
}

/// The credentials and turns of the pane sessions of one hub generation.
pub struct PaneTools {
    pool: SqlitePool,
    runtime: Arc<SupervisorRuntime>,
    registry: &'static Registry,
    /// Where the credential files are kept.
    root: PathBuf,
    admits: Admits,
    /// The open turn of each session.
    open: Mutex<HashMap<String, Live>>,
}

fn store(error: sqlx::Error) -> WorkToolRejection {
    WorkToolRejection::new("SUPERVISOR_STORE", &error.to_string())
}

fn lease_lost() -> WorkToolRejection {
    WorkToolRejection::new(
        PANE_LEASE_LOST,
        "this computer does not hold the supervisor lease",
    )
}

fn no_turn() -> WorkToolRejection {
    WorkToolRejection::new(PANE_NO_TURN, "no running turn of this pane session")
}

fn requester_of(kind: &str, principal: String) -> Requester {
    match kind {
        "webhook" => Requester::Webhook(principal),
        _ => Requester::Person(principal),
    }
}

fn valid_session(session: &str) -> Result<(), WorkToolRejection> {
    if session.trim().is_empty() || session.chars().any(char::is_control) {
        return Err(WorkToolRejection::new(
            "INVALID_REQUEST",
            "a pane session needs a name without control characters",
        ));
    }
    Ok(())
}

impl PaneTools {
    /// Only the owner is admitted until [`Self::with_admission`] says who else is.
    pub fn new(
        pool: SqlitePool,
        runtime: Arc<SupervisorRuntime>,
        registry: &'static Registry,
        root: PathBuf,
    ) -> Self {
        Self {
            pool,
            runtime,
            registry,
            root,
            admits: Arc::new(|_| false),
            open: Mutex::default(),
        }
    }

    /// Who besides the owner is admitted, asked again at each call.
    pub fn with_admission(mut self, admits: Admits) -> Self {
        self.admits = admits;
        self
    }

    fn open(&self) -> MutexGuard<'_, HashMap<String, Live>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Binds every stored credential and closes, as unknown, every turn a previous hub left open.
    async fn start(&self) -> Result<Vec<ReconciledTurn>, WorkToolRejection> {
        let stored: Vec<(String, Vec<u8>)> =
            sqlx::query_as("SELECT session, credential_sha256 FROM supervisor_pane_credentials")
                .fetch_all(&self.pool)
                .await
                .map_err(store)?;
        for (session, digest) in stored {
            match <[u8; 32]>::try_from(digest) {
                Ok(digest) => self
                    .registry
                    .bind_digest(digest, &session_scope(&session), ACTOR),
                Err(_) => tracing::warn!(
                    session,
                    "a pane session's stored credential digest is malformed; its pane must be issued a new one"
                ),
            }
        }
        sqlx::query_as(&format!(
            "UPDATE supervisor_pane_turns SET closed_at = {NOW}, closed_by = 'unknown'
              WHERE closed_at IS NULL RETURNING request_id, session"
        ))
        .fetch_all(&self.pool)
        .await
        .map_err(store)
    }

    fn credential_file(&self, scope: &ConversationScope) -> PathBuf {
        self.root.join(scope.key())
    }

    /// Gives `session` a new credential, which ends the one it had, and returns how its agent is
    /// handed it: the MCP entry of its launch profile, or the CLI form where MCP is unavailable.
    /// If the file cannot be written the old credential is ended all the same and this fails:
    /// the pane can call nothing until a later issue succeeds.
    pub async fn issue(&self, session: &str) -> Result<IssuedTools, WorkToolRejection> {
        valid_session(session)?;
        let scope = session_scope(session);
        let credential = core_tools::new_credential();
        let digest = core_tools::digest(&credential);
        let stored = sqlx::query(&format!(
            "INSERT INTO supervisor_pane_credentials (session, credential_sha256) VALUES (?, ?)
             ON CONFLICT(session) DO UPDATE
                SET credential_sha256 = excluded.credential_sha256, rotated_at = {NOW}"
        ))
        .bind(session)
        .bind(&digest[..])
        .execute(&self.pool)
        .await;
        if let Err(error) = stored {
            // The old credential may have leaked: it ends in this hub whatever the store says.
            self.registry.unbind(|bound| *bound == scope);
            return Err(store(error));
        }
        self.registry.bind_digest(digest, &scope, ACTOR);
        let file = self.credential_file(&scope);
        let target = file.clone();
        crate::running_bot::spawn_blocking(move || write_credential(&target, &credential))
            .await
            .map_err(|error| WorkToolRejection::new(PANE_CREDENTIAL_WRITE, &error.to_string()))?
            .map_err(|error| WorkToolRejection::new(PANE_CREDENTIAL_WRITE, &error.to_string()))?;
        Ok(core_tools::file_tools(&file))
    }

    /// Records the pane `session` runs in, so its supervisor never answers its own prompts.
    pub async fn set_pane(
        &self,
        session: &str,
        pane: &SessionRef,
    ) -> Result<(), WorkToolRejection> {
        let updated =
            sqlx::query("UPDATE supervisor_pane_credentials SET pane = ? WHERE session = ?")
                .bind(pane.as_str())
                .bind(session)
                .execute(&self.pool)
                .await
                .map_err(store)?;
        if updated.rows_affected() == 0 {
            return Err(WorkToolRejection::new(
                PANE_SESSION_UNKNOWN,
                "this pane session has no credential",
            ));
        }
        Ok(())
    }

    /// Opens the turn of a message the pane reported typed and returns its turn token. Refused
    /// on standby, for a session without a credential, while the session has an open turn, and
    /// for a message that already had one (unless [`OpenTurn::resumes`] may reopen it).
    pub async fn open_turn(&self, turn: OpenTurn<'_>) -> Result<u64, WorkToolRejection> {
        self.begin(turn, false).await
    }

    /// [`Self::open_turn`] for a turn whose requester gets at most an admitted member's tools,
    /// the owner included, and whose message points at none of the owner's questions: a turn of a
    /// shared channel, whose rights are the channel's whoever speaks.
    pub async fn open_member_turn(&self, turn: OpenTurn<'_>) -> Result<u64, WorkToolRejection> {
        self.begin(turn, true).await
    }

    async fn begin(&self, turn: OpenTurn<'_>, member_only: bool) -> Result<u64, WorkToolRejection> {
        valid_session(turn.session)?;
        if !crate::holder::is_holder_now() {
            return Err(lease_lost());
        }
        let scope = session_scope(turn.session);
        if !self.registry.is_bound(&scope) {
            return Err(WorkToolRejection::new(
                PANE_SESSION_UNKNOWN,
                "this pane session has no credential",
            ));
        }
        if self.open().contains_key(turn.session) {
            return Err(WorkToolRejection::new(
                PANE_TURN_OPEN,
                "this pane session already has a running turn",
            ));
        }
        let (kind, principal) = (turn.requester.kind(), turn.requester.principal());
        if turn.resumes {
            let reopened = sqlx::query(
                "UPDATE supervisor_pane_turns SET closed_at = NULL, closed_by = NULL
                  WHERE request_id = ? AND session = ? AND requester_kind = ? AND requester = ?
                    AND closed_by = 'unknown'",
            )
            .bind(turn.request_id)
            .bind(turn.session)
            .bind(kind)
            .bind(principal)
            .execute(&self.pool)
            .await
            .map_err(store)?;
            if reopened.rows_affected() == 0 {
                return Err(WorkToolRejection::new(
                    PANE_TURN_NOT_RESUMABLE,
                    "no turn of this message by this person was cut off by a hub restart",
                ));
            }
        } else {
            let inserted = sqlx::query(
                "INSERT INTO supervisor_pane_turns (request_id, session, requester_kind, requester, hub_event, pane)
                 VALUES (?, ?, ?, ?, ?, (SELECT pane FROM supervisor_pane_sessions WHERE session = ?))",
            )
            .bind(turn.request_id)
            .bind(turn.session)
            .bind(kind)
            .bind(principal)
            .bind(turn.hub_event)
            .bind(turn.session)
            .execute(&self.pool)
            .await;
            match inserted {
                Ok(_) => {}
                Err(sqlx::Error::Database(error)) if error.is_unique_violation() => {
                    return Err(WorkToolRejection::new(
                        PANE_TURN_SEEN,
                        "this message already had a turn, or the session has a running one",
                    ));
                }
                Err(error) => return Err(store(error)),
            }
        }
        let channel = OwnerChannel {
            channel_key: std::borrow::Cow::Owned(scope.channel_key.clone()),
            adapter: turn.adapter,
            owner_authored: matches!(turn.requester, Requester::Person(_)) && !turn.hub_event,
        };
        let reference = if member_only {
            None
        } else {
            self.reference(&turn).await
        };
        let guard = AppTurnGuard::begin_requested(
            self.runtime.turns(),
            channel,
            turn.request_id,
            turn.text,
            turn.requester.clone(),
            reference,
            turn.binding_id.clone(),
        );
        let token = guard.token();
        self.registry.begin_turn(&scope, token, Grants::Requester);
        self.open().insert(
            turn.session.to_owned(),
            Live {
                request_id: turn.request_id.to_owned(),
                scope,
                requester: turn.requester,
                member_only,
                hub_event: turn.hub_event,
                guard,
            },
        );
        Ok(token)
    }

    /// The question the owner's message `turn` points at, as its surface recorded it
    /// ([`message_answers::turn_reference`]). Nobody else's message points at his questions.
    async fn reference(&self, turn: &OpenTurn<'_>) -> Option<super::turns::Reference> {
        let Requester::Person(sender) = &turn.requester else {
            return None;
        };
        let owner = admission::installation_owner(&self.pool).await.ok()?;
        if *sender != owner {
            return None;
        }
        message_answers::turn_reference(&self.pool, turn.adapter, &owner, turn.request_id)
            .await
            .map_err(|error| tracing::warn!(%error, "what a message points at was not read"))
            .ok()
            .flatten()
    }

    /// Closes the turn of `request_id`: its tools stop at once, a completed turn finishes what
    /// its message settled, and the record its reply is rendered from is returned. `None` when
    /// no turn of that message is open here; a second close is that. A turn whose closing could
    /// not be stored has no grants all the same, and the next hub start closes its row.
    pub async fn close_turn(
        &self,
        request_id: &str,
        end: TurnEnd,
    ) -> Result<Option<ClosedTurn>, WorkToolRejection> {
        let live = {
            let mut open = self.open();
            let session = open
                .iter()
                .find(|(_, live)| live.request_id == request_id)
                .map(|(session, _)| session.clone());
            session.and_then(|session| open.remove(&session))
        };
        let Some(live) = live else {
            // A row whose closing failed before is closed now.
            self.close_row(request_id, end).await?;
            return Ok(None);
        };
        let token = live.guard.token();
        self.registry.end_turn(token);
        if end == TurnEnd::Completed {
            self.registry.finish_turn(&live.scope, token).await;
        }
        let record = live.guard.record();
        drop(live.guard);
        self.close_row(request_id, end).await?;
        Ok(Some(ClosedTurn {
            request_id: live.request_id,
            requester: live.requester,
            end,
            record,
        }))
    }

    async fn close_row(&self, request_id: &str, end: TurnEnd) -> Result<(), WorkToolRejection> {
        sqlx::query(&format!(
            "UPDATE supervisor_pane_turns SET closed_at = {NOW}, closed_by = ?
              WHERE request_id = ? AND closed_at IS NULL"
        ))
        .bind(end.as_str())
        .bind(request_id)
        .execute(&self.pool)
        .await
        .map_err(store)?;
        Ok(())
    }

    /// Closes the open turn of `session`, if any, as `end` (Stop, pane or agent exit).
    pub async fn close_session(
        &self,
        session: &str,
        end: TurnEnd,
    ) -> Result<Option<ClosedTurn>, WorkToolRejection> {
        let request_id = self.open().get(session).map(|live| live.request_id.clone());
        match request_id {
            Some(request_id) => self.close_turn(&request_id, end).await,
            None => Ok(None),
        }
    }

    /// Stop of `session`: its turn ends as stopped and its credential is replaced.
    pub async fn stop(
        &self,
        session: &str,
    ) -> Result<(Option<ClosedTurn>, IssuedTools), WorkToolRejection> {
        let closed = self.close_session(session, TurnEnd::Stopped).await?;
        let tools = self.issue(session).await?;
        Ok((closed, tools))
    }

    /// The end of `session` (its channel was removed, its owner closed it): its turn ends as
    /// `end`, and its credential is unbound first, then deleted with its file, so it is in
    /// effect nowhere, also not after a hub restart.
    pub async fn retire(
        &self,
        session: &str,
        end: TurnEnd,
    ) -> Result<Option<ClosedTurn>, WorkToolRejection> {
        let scope = session_scope(session);
        self.registry.unbind(|bound| *bound == scope);
        let closed = self.close_session(session, end).await?;
        sqlx::query("DELETE FROM supervisor_pane_credentials WHERE session = ?")
            .bind(session)
            .execute(&self.pool)
            .await
            .map_err(store)?;
        let file = self.credential_file(&scope);
        crate::running_bot::spawn_blocking(move || match std::fs::remove_file(&file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        })
        .await
        .map_err(|error| WorkToolRejection::new(PANE_CREDENTIAL_WRITE, &error.to_string()))?
        .map_err(|error| WorkToolRejection::new(PANE_CREDENTIAL_WRITE, &error.to_string()))?;
        Ok(closed)
    }

    /// Authorizes a call of the live turn `turn` of `scope`: the tools it may call now, from its
    /// requester's rights at this moment. On standby it ends the turn as lease lost and grants
    /// nothing.
    pub(crate) async fn authorize(
        &self,
        scope: &ConversationScope,
        turn: u64,
    ) -> Result<Grants, WorkToolRejection> {
        if !crate::holder::is_holder_now() {
            if let Some(session) = session_of(scope) {
                self.close_session(session, TurnEnd::LeaseLost).await?;
            }
            return Err(lease_lost());
        }
        let requester = self
            .runtime
            .turns()
            .requester(Some(turn))
            .ok_or_else(no_turn)?;
        let Requester::Person(principal) = requester else {
            // Webhook text orders nothing.
            return Ok(Grants::Only(Vec::new()));
        };
        let owner = match admission::installation_owner(&self.pool).await {
            Ok(owner) => Some(owner),
            // No owner, or several: nobody has the owner's rights.
            Err(AdmissionError::Unauthorized(_)) => None,
            Err(error) => return Err(WorkToolRejection::new(error.code(), &error.to_string())),
        };
        let (member_only, hub_event) = session_of(scope)
            .and_then(|session| {
                self.open()
                    .get(session)
                    .map(|live| (live.member_only, live.hub_event))
            })
            .unwrap_or((false, false));
        let is_owner = owner.as_deref() == Some(principal.as_str());
        let grants = if is_owner && !member_only {
            Grants::All
        } else if is_owner || (self.admits)(&principal) {
            Grants::Only(MEMBER_TOOLS.to_vec())
        } else {
            return Err(WorkToolRejection::new(
                PANE_NOT_ADMITTED,
                "the person this turn answers is not admitted to the supervisor",
            ));
        };
        if !hub_event {
            return Ok(grants);
        }
        // A hub event never acts with more than reads and a held submit, and never with more than
        // its requester has: a shared channel's event reads no session of the owner.
        Ok(Grants::Only(match grants {
            Grants::Only(tools) => tools
                .into_iter()
                .filter(|tool| HUB_EVENT_TOOLS.contains(tool))
                .collect(),
            _ => HUB_EVENT_TOOLS.to_vec(),
        }))
    }

    /// The end of the hub generation these tools belong to: every open turn ends as unknown
    /// and every session gets a new credential, so none issued before outlives the generation.
    async fn end(&self) {
        let open: Vec<String> = self
            .open()
            .values()
            .map(|live| live.request_id.clone())
            .collect();
        for request_id in open {
            if let Err(failure) = self.close_turn(&request_id, TurnEnd::Unknown).await {
                tracing::warn!(request_id, code = %failure.code, message = %failure.message, "a pane session turn's end was not stored; the next hub start closes it");
            }
        }
        let sessions: Result<Vec<String>, _> =
            sqlx::query_scalar("SELECT session FROM supervisor_pane_credentials")
                .fetch_all(&self.pool)
                .await;
        let sessions = match sessions {
            Ok(sessions) => sessions,
            Err(error) => {
                tracing::warn!(%error, "the pane sessions were not read; their credentials end without replacements");
                self.registry.unbind(|bound| session_of(bound).is_some());
                return;
            }
        };
        for session in sessions {
            if let Err(failure) = self.issue(&session).await {
                tracing::warn!(session, code = %failure.code, message = %failure.message, "a pane session's credential was not replaced");
            }
        }
    }
}

/// Writes `credential` to `path`, readable by the user alone, replacing what is there only once
/// the new file is complete.
fn write_credential(path: &Path, credential: &str) -> std::io::Result<()> {
    let folder = path
        .parent()
        .ok_or_else(|| std::io::Error::other("the credential file has no folder"))?;
    std::fs::create_dir_all(folder)?;
    ferryx_foundation::private_file::private_file(folder).map_err(std::io::Error::other)?;
    let staged = path.with_extension(uuid::Uuid::new_v4().simple().to_string());
    let written = crate::archive::create_private(&staged).and_then(|mut file| {
        ferryx_foundation::private_file::private_file(&staged).map_err(std::io::Error::other)?;
        file.write_all(credential.as_bytes())?;
        file.sync_all()
    });
    let renamed = written.and_then(|()| std::fs::rename(&staged, path));
    if renamed.is_err() {
        if let Err(error) = std::fs::remove_file(&staged) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%error, "a staged credential file was not removed");
            }
        }
    }
    renamed
}

/// Makes `tools` the pane session tools of the running hub generation: binds the stored
/// credentials and closes, as unknown, the turns a previous hub left open, which it returns.
pub async fn install(
    tools: PaneTools,
) -> Result<(Arc<PaneTools>, Vec<ReconciledTurn>), WorkToolRejection> {
    let reconciled = tools.start().await?;
    for turn in &reconciled {
        tracing::warn!(request_id = %turn.request_id, session = %turn.session, "a pane session turn a previous hub left open was closed as unknown");
    }
    let tools = Arc::new(tools);
    tools.registry.install_panes(Some(Arc::clone(&tools)));
    Ok((tools, reconciled))
}

/// The pane session tools of the running hub generation.
pub fn installed() -> Option<Arc<PaneTools>> {
    core_tools::hub().panes()
}

/// The end of the hub generation `runtime`: its pane session turns end as unknown, every
/// session gets a new credential and the tools are uninstalled.
pub async fn end_generation(runtime: u64) {
    let Some(tools) = installed().filter(|tools| tools.runtime.id() == runtime) else {
        return;
    };
    tools.end().await;
    if installed().is_some_and(|current| Arc::ptr_eq(&current, &tools)) {
        tools.registry.install_panes(None);
    }
}

/// The message and person the work `goal_id` came from, when a pane session submitted it.
pub async fn work_origin(
    pool: &SqlitePool,
    goal_id: &str,
) -> Result<Option<WorkOrigin>, sqlx::Error> {
    let row: Option<(String, String, String, String)> = sqlx::query_as(
        "SELECT session, request_id, requester_kind, requester FROM supervisor_pane_work
          WHERE goal_id = ?",
    )
    .bind(goal_id)
    .fetch_optional(pool)
    .await?;
    Ok(
        row.map(|(session, request_id, kind, principal)| WorkOrigin {
            session,
            request_id,
            requester: requester_of(&kind, principal),
        }),
    )
}

/// The work tools of pane session scopes. It serves only the live turn of the scope's session,
/// refuses work of another session and a supervisor approving for itself, and passes the rest
/// to the owner conversation's tools ([`AppWorkTools`]) with the turn's channel. Who may call
/// which tool is decided before ([`PaneTools::authorize`]).
pub struct PaneWorkTools {
    pool: SqlitePool,
    runtime: Arc<SupervisorRuntime>,
    sessions: Option<Arc<SessionTools>>,
}

impl PaneWorkTools {
    pub fn new(pool: SqlitePool, runtime: Arc<SupervisorRuntime>) -> Self {
        Self {
            pool,
            runtime,
            sessions: None,
        }
    }

    /// Serves the session tools (list, read, answer, send, stop) too.
    pub fn with_sessions(mut self, sessions: Arc<SessionTools>) -> Self {
        self.sessions = Some(sessions);
        self
    }

    fn tools(&self, channel: OwnerChannel) -> AppWorkTools {
        let tools = AppWorkTools::on(self.pool.clone(), Arc::clone(&self.runtime), channel);
        match &self.sessions {
            Some(sessions) => tools.with_sessions(Arc::clone(sessions)),
            None => tools,
        }
    }

    async fn own_pane(&self, session: &str) -> Result<Option<String>, WorkToolRejection> {
        let pane: Option<Option<String>> =
            sqlx::query_scalar("SELECT pane FROM supervisor_pane_credentials WHERE session = ?")
                .bind(session)
                .fetch_optional(&self.pool)
                .await
                .map_err(store)?;
        Ok(pane.flatten())
    }

    async fn of_this_session(&self, session: &str, goal_id: &str) -> Result<(), WorkToolRejection> {
        let origin = work_origin(&self.pool, goal_id).await.map_err(store)?;
        match origin {
            Some(origin) if origin.session == session => Ok(()),
            _ => Err(WorkToolRejection::new(
                PANE_NOT_THIS_SESSION,
                "that work was not ordered in this session",
            )),
        }
    }

    /// Whether `session` is one of the owner's own sessions. Every other session (a shared
    /// channel, another person, a webhook) reaches only the panes of work it ordered itself.
    async fn is_owner_session(&self, session: &str) -> Result<bool, WorkToolRejection> {
        let kind: Option<String> =
            sqlx::query_scalar("SELECT kind FROM supervisor_pane_sessions WHERE session = ?")
                .bind(session)
                .fetch_optional(&self.pool)
                .await
                .map_err(store)?;
        Ok(kind.as_deref() == Some("owner"))
    }

    /// The worker panes of the work `session` ordered, its plan parts included. A role pane of a
    /// session (supervisor or channel) is never one of them.
    async fn ordered_panes(&self, session: &str) -> Result<Vec<SessionRef>, WorkToolRejection> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "WITH RECURSIVE work(goal_id) AS (
                 SELECT goal_id FROM supervisor_pane_work WHERE session = ?1
                 UNION
                 SELECT p.child_goal_id FROM supervisor_goal_parts p
                   JOIN work w ON p.parent_goal_id = w.goal_id)
             SELECT ?2, r.fap_thread FROM supervisor_goal_runs r
               JOIN work w ON w.goal_id = r.goal_id
              WHERE r.fap_thread IS NOT NULL AND r.pane_state IS NOT NULL
             UNION
             SELECT b.host_id, b.provider_session_id FROM supervisor_execution_bindings b
               JOIN work w ON w.goal_id = b.goal_id
              WHERE b.kind = 'pty' AND b.provider_session_id IS NOT NULL",
        )
        .bind(session)
        .bind(crate::agent_control::LOCAL_HOST_ID)
        .fetch_all(&self.pool)
        .await
        .map_err(store)?;
        let roles: Vec<String> = sqlx::query_scalar(
            "SELECT pane FROM supervisor_pane_sessions WHERE pane IS NOT NULL
             UNION SELECT pane FROM supervisor_pane_credentials WHERE pane IS NOT NULL",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(store)?;
        Ok(rows
            .into_iter()
            .map(|(host, pane)| SessionRef::new(&host, &pane))
            .filter(|pane| {
                !roles
                    .iter()
                    .any(|role| role == pane.as_str() || role == pane.backend_session_id())
            })
            .collect())
    }

    /// Refuses a session tool call of a non-owner session on a pane it did not order work in.
    async fn reachable(&self, session: &str, target: &SessionRef) -> Result<(), WorkToolRejection> {
        if self.ordered_panes(session).await?.contains(target) {
            return Ok(());
        }
        Err(WorkToolRejection::new(
            PANE_NOT_THIS_SESSION,
            "this session may reach only the panes of work it ordered itself",
        ))
    }

    /// Whether the running turn itself asked the question `question_id`.
    fn asked_in_turn(&self, turn: Option<u64>, question_id: &str) -> bool {
        let turns = self.runtime.turns();
        let asked = turn.and_then(|token| {
            let state = turns.lock();
            let outcomes = &state.live.get(&token)?.record.outcomes;
            serde_json::to_string(outcomes).ok()
        });
        asked.is_some_and(|outcomes| !question_id.is_empty() && outcomes.contains(question_id))
    }

    /// The turn's own outcomes and the open work of this session.
    async fn status(&self, session: &str, turn: Option<u64>) -> Result<Value, WorkToolRejection> {
        let turns = self.runtime.turns();
        let outcomes = turn
            .and_then(|token| {
                turns
                    .lock()
                    .live
                    .get(&token)
                    .map(|live| live.record.outcomes.clone())
            })
            .ok_or_else(no_turn)?;
        let open: Vec<OpenGoal> = sqlx::query_as(
            "SELECT g.goal_id, l.title, g.run_state, g.state_detail, g.revision
               FROM supervisor_pane_work w
               JOIN supervisor_goals g ON g.goal_id = w.goal_id
               JOIN lanes l ON l.key = g.lane_key
              WHERE w.session = ? AND g.run_state NOT IN ('completed','cancelled')
              ORDER BY g.created_at, g.goal_id",
        )
        .bind(session)
        .fetch_all(&self.pool)
        .await
        .map_err(store)?;
        let mut reply = json!({ "outcomes": outcomes });
        if !open.is_empty() {
            reply["openGoals"] = json!(open);
            turns.update(turn, |record| record.status_used = true);
        }
        Ok(reply)
    }

    /// Names the message and person of the work a submit registered.
    async fn record_work(
        &self,
        session: &str,
        turn: Option<u64>,
        answer: &Value,
    ) -> Result<(), WorkToolRejection> {
        let Some(goal_id) = answer.pointer("/receipt/goal_id").and_then(Value::as_str) else {
            return Ok(());
        };
        let turns = self.runtime.turns();
        let request_id = turn
            .and_then(|token| {
                turns
                    .lock()
                    .live
                    .get(&token)
                    .map(|live| live.request_id.clone())
            })
            .ok_or_else(no_turn)?;
        let requester = turns.requester(turn).ok_or_else(no_turn)?;
        sqlx::query(
            "INSERT INTO supervisor_pane_work (goal_id, session, request_id, requester_kind, requester)
             VALUES (?, ?, ?, ?, ?) ON CONFLICT(goal_id) DO NOTHING",
        )
        .bind(goal_id)
        .bind(session)
        .bind(&request_id)
        .bind(requester.kind())
        .bind(requester.principal())
        .execute(&self.pool)
        .await
        .map_err(store)?;
        Ok(())
    }
}

/// The refusal of a tool that reads or changes what is the owner's alone.
fn owners_own() -> WorkToolRejection {
    WorkToolRejection::new(
        PANE_NOT_THIS_SESSION,
        "that is the owner's own: he asks for it in the Ferryx app or his direct message",
    )
}

#[async_trait]
impl WorkToolHandler for PaneWorkTools {
    async fn handle(&self, request: WorkToolRequest) -> Result<Value, WorkToolRejection> {
        let session = session_of(&request.scope).ok_or_else(no_turn)?.to_owned();
        let session = session.as_str();
        let channel = live_turn_channel(self.runtime.turns(), request.turn)
            .filter(|channel| channel.channel_key == request.scope.channel_key)
            .ok_or_else(no_turn)?;
        // A shared channel, another person or a webhook never reaches the owner's panes or
        // another session's: only the workers of the work it ordered itself (E2E-13).
        // Neither is anything the owner keeps for himself read or changed there, even in his own
        // turn: the reply is visible to others.
        if !self.is_owner_session(session).await? {
            match &request.call {
                WorkToolCall::BacklogList { .. }
                | WorkToolCall::BacklogUpdate { .. }
                | WorkToolCall::ActionItemResolve { .. }
                | WorkToolCall::Memory(MemoryCall::Recall { .. } | MemoryCall::Forget { .. })
                | WorkToolCall::Secretary(
                    SecretaryCall::ListJobs { .. }
                    | SecretaryCall::CancelJob { .. }
                    | SecretaryCall::CalendarList { .. },
                ) => return Err(owners_own()),
                WorkToolCall::RecommendOption { question_id, .. }
                    if !self.asked_in_turn(request.turn, question_id) =>
                {
                    return Err(owners_own())
                }
                WorkToolCall::ReadSession { session_ref, .. }
                | WorkToolCall::SendToSession { session_ref, .. }
                | WorkToolCall::StopSession { session_ref }
                | WorkToolCall::AnswerPrompt { session_ref, .. } => {
                    self.reachable(session, session_ref).await?;
                }
                WorkToolCall::ListSessions => {
                    let sessions = self.sessions.as_ref().ok_or_else(|| {
                        WorkToolRejection::new(
                            "SUPERVISOR_SESSION_FAILED",
                            "the session tools are not installed",
                        )
                    })?;
                    let ordered = self.ordered_panes(session).await?;
                    let fleet = sessions.fleet().await.map_err(|error| {
                        WorkToolRejection::new("SUPERVISOR_SESSION_FAILED", &error.to_string())
                    })?;
                    let visible: Vec<_> = fleet
                        .into_iter()
                        .filter(|listed| ordered.contains(&listed.session_ref))
                        .collect();
                    return Ok(json!({ "sessions": visible }));
                }
                _ => {}
            }
        }
        match &request.call {
            WorkToolCall::AnswerPrompt { session_ref, .. }
            | WorkToolCall::SendToSession { session_ref, .. }
            | WorkToolCall::StopSession { session_ref } => {
                // Any spelling of the pane's ref names the same daemon session.
                let own = self.own_pane(session).await?;
                let own = own.as_deref().map(|own| {
                    SessionRef::parse(own)
                        .map(|own| own.backend_session_id().to_owned())
                        .unwrap_or_else(|_| own.to_owned())
                });
                if own.as_deref() == Some(session_ref.backend_session_id()) {
                    return Err(WorkToolRejection::new(
                        PANE_SELF_APPROVAL,
                        "the supervisor never answers, types into or stops its own pane; the owner does",
                    ));
                }
            }
            WorkToolCall::Secretary(SecretaryCall::CalendarDecide {
                proposal_id,
                approve: true,
            }) => {
                let text = self.runtime.turns().text(request.turn).unwrap_or_default();
                if !text.contains(proposal_id.as_str()) {
                    return Err(WorkToolRejection::new(
                        PANE_SELF_APPROVAL,
                        "only a message of the owner that names the proposal approves it",
                    ));
                }
            }
            WorkToolCall::Correct { goal_id, .. }
            | WorkToolCall::Cancel { goal_id }
            | WorkToolCall::Status {
                goal_id: Some(goal_id),
            } => self.of_this_session(session, goal_id).await?,
            WorkToolCall::Status { goal_id: None } => {
                return self.status(session, request.turn).await;
            }
            _ => {}
        }
        let submits = matches!(
            request.call,
            WorkToolCall::Submit { .. } | WorkToolCall::SubmitPlan { .. }
        );
        let turn = request.turn;
        let answer = self.tools(channel).handle(request).await?;
        if submits {
            // A failed record is retried with the same message: admission answers its goal again.
            self.record_work(session, turn, &answer).await?;
        }
        Ok(answer)
    }

    async fn finish_turn(&self, scope: &ConversationScope, turn: u64) {
        let live = live_turn_channel(self.runtime.turns(), Some(turn));
        if let Some(channel) = live.filter(|live| live.channel_key == scope.channel_key) {
            self.tools(channel).finish_turn(scope, turn).await;
        }
    }
}

/// Closes a self-handled action item; a named goal must exist.
pub async fn handle_action_item_resolve(
    pool: &SqlitePool,
    item: &str,
    resolution: Resolution,
    now_ms: i64,
) -> Result<Value, WorkToolRejection> {
    if let Resolution::Goal(goal_id) = &resolution {
        let exists: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM supervisor_goals WHERE goal_id = ?")
                .bind(goal_id)
                .fetch_optional(pool)
                .await
                .map_err(store)?;
        if exists.is_none() {
            return Err(WorkToolRejection::new(
                "SUPERVISOR_WORK_INVALID",
                "goal does not exist",
            ));
        }
    }
    let resolved = resolve_item(pool, item, resolution, now_ms)
        .await
        .map_err(|error| WorkToolRejection::new("SUPERVISOR_STORE", &error.to_string()))?;
    if !resolved {
        return Err(WorkToolRejection::new(
            PANE_ACTION_ITEM_NOT_FOUND,
            "action item is unknown or already closed",
        ));
    }
    Ok(json!({ "ok": true, "item": item }))
}

#[cfg(test)]
mod tests;
