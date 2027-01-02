//! Resuming the agent conversation of a restored pane through the ordinary spawn path, which
//! proves the conversation and its directory first. A conversation that cannot be resumed leaves
//! the pane interrupted, never replaced by a shell, and keeps no claim.

use super::listing::{AGENT_PROCESS_SURVIVED, PROCESSES_UNLISTED};
use super::records::RestoreSpawn;
use super::recovery::{REASON_AGENT_NOT_RESUMABLE, REASON_PROCESS_SURVIVED};
use super::shell::{restore_shell, REASON_CWD_MISSING, REASON_SPAWN_FAILED};
use super::store::{PaneContinuity, PaneRecord, PaneState};
use crate::agent_accounts::{AccountProvider, AgentAccountStore};
use crate::daemon::protocol::{PaneContinuityState, TerminalStartup, PANE_NOT_RESTORABLE};
use crate::daemon::session_service::{
    DaemonSessionService, ProviderSessionClaimKey, SpawnClaim, SpawnError, SpawnOptions,
    RESTORE_CLAIM,
};
use ferryx_foundation::agent_session::{AgentProviderSession, AgentProviderSessionKey};
use parking_lot::Mutex;
use std::{
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

pub const REASON_CONVERSATION_MISSING: &str = "conversationMissing";
pub const REASON_CWD_MISMATCH: &str = "cwdMismatch";
pub const REASON_AGENT_NOT_INSTALLED: &str = "agentNotInstalled";
pub const REASON_ACCOUNT_MISSING: &str = "accountMissing";

/// Why a resume left no session of its own.
enum Unresumed {
    /// The conversation runs in this session already.
    LiveIn(String),
    /// The user has to act; retrying by itself cannot help.
    Interrupted(&'static str),
    Failed,
    /// The machine's processes could not be listed, so the old agent may still run.
    Unlisted,
    /// A close won; the record already says so.
    Cancelled,
}

/// Blocking. The account the conversation runs under: `None` for the default home, an error when
/// the pane's account or its home is gone.
fn restore_account(account_id: Option<&str>, program: &str) -> Result<Option<String>, Unresumed> {
    let (Some(account_id), Some(provider)) = (
        account_id,
        AccountProvider::from_command(&[program.to_string()]),
    ) else {
        return Ok(None);
    };
    let missing = || Unresumed::Interrupted(REASON_ACCOUNT_MISSING);
    let store = AgentAccountStore::from_env().map_err(|_| missing())?;
    // An account of another provider was left by an earlier agent in this pane.
    if store.profile(account_id).map_err(|_| missing())?.provider != provider {
        return Ok(None);
    }
    store
        .existing_account_home(account_id)
        .map_err(|_| missing())?
        .ok_or_else(missing)?;
    Ok(Some(account_id.to_string()))
}

fn unresumed(error: SpawnError) -> Unresumed {
    match error {
        SpawnError::AgentSessionConflict {
            existing_session_id,
            ..
        } => Unresumed::LiveIn(existing_session_id),
        SpawnError::InvalidAgentResume(_) => Unresumed::Interrupted(REASON_AGENT_NOT_RESUMABLE),
        SpawnError::Other(code) => match code.as_str() {
            "AGENT_TRANSCRIPT_UNVERIFIED" => Unresumed::Interrupted(REASON_CONVERSATION_MISSING),
            "AGENT_CWD_MISMATCH" | "INVALID_PATH" => Unresumed::Interrupted(REASON_CWD_MISMATCH),
            "AGENT_NOT_INSTALLED" => Unresumed::Interrupted(REASON_AGENT_NOT_INSTALLED),
            "AGENT_RESUME_UNSUPPORTED" => Unresumed::Interrupted(REASON_AGENT_NOT_RESUMABLE),
            AGENT_PROCESS_SURVIVED => Unresumed::Interrupted(REASON_PROCESS_SURVIVED),
            PROCESSES_UNLISTED => Unresumed::Unlisted,
            "PANE_RESTORE_CANCELLED" => Unresumed::Cancelled,
            _ => Unresumed::Failed,
        },
        _ => Unresumed::Failed,
    }
}

impl DaemonSessionService {
    /// Resumes the conversation of a pane that is `restoring`. `claim` is the one the plan holds.
    /// The error is a wire code, and the reason is in the pane's record; or it is
    /// [`PROCESSES_UNLISTED`], and the pane is left restoring for the caller.
    pub(super) async fn resume_pane(
        &self,
        record: PaneRecord,
        claim: Option<SpawnClaim>,
    ) -> Result<(), String> {
        let session_id = record.session_id.clone();
        let workspace_id = record.workspace_id.clone();
        let (state, reason) = match self.try_resume(record, claim).await {
            Ok(()) => return Ok(()),
            Err(Unresumed::LiveIn(existing)) if self.session_is_live(&existing) => {
                self.show_live_session(session_id, &workspace_id, existing)
                    .await;
                return Ok(());
            }
            Err(Unresumed::Unlisted) => return Err(PROCESSES_UNLISTED.into()),
            Err(Unresumed::Cancelled) => return Err(PANE_NOT_RESTORABLE.into()),
            Err(Unresumed::Interrupted(reason)) => (PaneContinuityState::Interrupted, reason),
            Err(Unresumed::LiveIn(_) | Unresumed::Failed) => {
                (PaneContinuityState::Failed, REASON_SPAWN_FAILED)
            }
        };
        tracing::warn!(%session_id, reason, "Could not resume a lost agent pane");
        let id = session_id.clone();
        self.pane_records
            .record(move |file| {
                if let Some(record) = file.records.get_mut(&id) {
                    if record.state == PaneState::Restoring {
                        record.state = PaneState::NotRunning;
                        record.continuity = PaneContinuity {
                            state,
                            reason: Some(reason.into()),
                        };
                        record.updated_at_ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map_or(0, |elapsed| elapsed.as_millis() as u64);
                    }
                }
            })
            .await;
        self.publish_pane_change(&workspace_id, &session_id);
        Err(PANE_NOT_RESTORABLE.into())
    }

    /// Every return drops `claim`, before the pane is parked.
    async fn try_resume(
        &self,
        record: PaneRecord,
        claim: Option<SpawnClaim>,
    ) -> Result<(), Unresumed> {
        let (Some(agent_type), Some(provider_session)) =
            (record.agent_type.clone(), record.provider_session.clone())
        else {
            return Err(Unresumed::Interrupted(REASON_AGENT_NOT_RESUMABLE));
        };
        if let Some(existing) =
            self.session_on_conversation(&record.session_id, &agent_type, &provider_session.id)
        {
            return Err(Unresumed::LiveIn(existing));
        }
        let plan =
            crate::terminal::shell::resolve_agent_resume_plan(&agent_type, &provider_session)
                .map_err(|_| Unresumed::Interrupted(REASON_AGENT_NOT_RESUMABLE))?;
        let (cwd, account_id) = (record.cwd.clone(), record.account_id.clone());
        let recorded = record.shell.clone();
        let (account_id, (shell, notice)) = ferryx_foundation::task::spawn_blocking(move || {
            if !Path::new(&cwd).is_dir() {
                return Err(Unresumed::Interrupted(REASON_CWD_MISSING));
            }
            let account = restore_account(account_id.as_deref(), &plan.program)?;
            Ok((account, restore_shell(recorded)))
        })
        .await
        .map_err(|_| Unresumed::Failed)??;
        let restore = RestoreSpawn {
            session_id: record.session_id.clone(),
            recovered_from: record
                .recovered_from
                .clone()
                .unwrap_or_else(|| record.session_id.clone()),
            attempts: record.attempts,
            continuity: PaneContinuity {
                state: PaneContinuityState::Restored,
                reason: None,
            },
            notice,
            preloaded_scrollback: None,
            account_id,
        };
        let options = SpawnOptions {
            worktree: record.worktree.clone(),
            cwd: Some(record.cwd.clone()),
            cols: record.cols,
            rows: record.rows,
            shell,
        };
        let startup = TerminalStartup::AgentResume {
            agent_type,
            provider_session,
            profile: None,
        };
        RESTORE_CLAIM
            .scope(
                Mutex::new(claim),
                Box::pin(self.handle_restore_spawn(
                    restore,
                    &record.client_request_id,
                    &record.workspace_id,
                    options,
                    Some(startup),
                )),
            )
            .await
            .map(drop)
            .map_err(unresumed)
    }

    /// Another live session that runs the conversation.
    fn session_on_conversation(
        &self,
        own_id: &str,
        agent_type: &str,
        provider_id: &str,
    ) -> Option<String> {
        let claim = ProviderSessionClaimKey::from_startup(Some(&TerminalStartup::AgentResume {
            agent_type: agent_type.to_string(),
            provider_session: AgentProviderSession {
                launcher: None,
                key: AgentProviderSessionKey::SessionId,
                id: provider_id.to_string(),
                transcript_path: None,
            },
            profile: None,
        }));
        let claimed = claim
            .and_then(|claim| self.provider_session_claims.lock().get(&claim).cloned())
            .filter(|owner| owner != own_id && self.session_is_live(owner));
        claimed.or_else(|| {
            self.terminal_service
                .list_sessions()
                .into_iter()
                .find(|id| {
                    id != own_id
                        && self.session_is_live(id)
                        && !self.session_agent_released(id)
                        && self
                            .session_provider_session(id)
                            .is_some_and(|provider| provider.id == provider_id)
                        && self.session_agent_type(id).is_some_and(|agent| {
                            crate::terminal::foreground::same_agent_family(&agent, agent_type)
                        })
                })
        })
    }

    /// Maps a restoring pane to the session that already runs its conversation.
    async fn show_live_session(&self, session_id: String, workspace_id: &str, existing: String) {
        let id = session_id.clone();
        self.pane_records
            .record(move |file| {
                if let Some(record) = file.records.get_mut(&id) {
                    if record.state == PaneState::Restoring {
                        record.replacement_id = Some(existing.clone());
                    }
                }
            })
            .await;
        self.republish_layouts().await;
        self.publish_pane_change(workspace_id, &session_id);
    }

    /// Announces how a restore or retry of `session_id` ended. A started pane publishes only
    /// `sessionStarted`, which carries no rows, so clients that listed it as `restoring` would
    /// keep doing so.
    pub(super) fn publish_settled_pane(&self, session_id: &str) {
        let id = self.pane_records.current_id(session_id);
        if let Some(record) = self.pane_records.get(&id) {
            self.publish_pane_change(&record.workspace_id, &id);
        }
    }

    /// Makes parked clients read the session list again.
    pub(super) fn publish_pane_change(&self, workspace_id: &str, session_id: &str) {
        (self.pane_change_publisher())(workspace_id, session_id);
    }

    /// [`Self::publish_pane_change`] for work that outlives its borrow of the service.
    pub(crate) fn pane_change_publisher(&self) -> impl Fn(&str, &str) + Clone + Send + 'static {
        let machine_events = self.workspace_service.machine_events.clone();
        let announce_locally = self.local_pane_announcer();
        move |workspace_id: &str, session_id: &str| {
            machine_events.publish(
                "inventoryInvalidated",
                Some(workspace_id),
                Some(session_id),
                serde_json::json!({ "sessionId": session_id, "workspaceId": workspace_id }),
            );
            // This machine's own windows hear it too: the retry may come from another machine.
            announce_locally(session_id);
        }
    }

    /// Makes the windows of this machine read the session list again.
    pub(crate) fn local_pane_announcer(&self) -> impl Fn(&str) + Clone + Send + 'static {
        let remote_event_tx = self.remote_event_tx.clone();
        let service = self.this.clone();
        move |session_id: &str| {
            ferryx_foundation::task::spawn(Self::place_when_due(
                service.clone(),
                vec![session_id.to_owned()],
            ));
            let _ = remote_event_tx.send(crate::daemon::protocol::DaemonRemoteEvent {
                event: "local_panes_changed".into(),
                payload: serde_json::json!({ "sessionId": session_id }),
            });
        }
    }
}
