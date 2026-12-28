//! What clients see of panes that have no process: the id that replaced a lost session, and the
//! rows of panes being restored, interrupted or failed, including layout leaves without a record.

use super::recovery::process_alive;
use super::shell::unrecorded_pane;
use super::store::{PaneKind, PaneRecord, PaneState};
use crate::daemon::protocol::{
    DaemonResponse, DaemonSessionDetails, PaneContinuityState, TerminalStartup,
};
use crate::daemon::session_service::{
    wire_worktree, DaemonSessionService, SpawnError, RESTORE_SPAWN,
};
use crate::terminal::foreground::same_agent_family;
use crate::worktree::WorktreeIdentity;
use crate::remote::machine_protocol::{RemoteTerminalTarget, Session};
use crate::remote::workspace_catalog::Catalog;
use crate::scoped_contracts::Epoch;
use std::{collections::BTreeSet, path::Path};

/// How a restore is told that the conversation's agent is still running.
pub(super) const AGENT_PROCESS_SURVIVED: &str = "AGENT_PROCESS_SURVIVED";

/// Whether launch arguments resume the latest conversation instead of naming one.
fn continues_latest(agent: &str, args: &[String]) -> bool {
    args.iter().any(|arg| {
        arg == "--continue"
            || (arg == "-c" && same_agent_family(agent, "claude"))
            || (arg == "--last" && same_agent_family(agent, "codex"))
    })
}

impl DaemonSessionService {
    /// The id that replaced a lost session. `None` while `session_id` itself has a PTY.
    pub fn replaced_session(&self, session_id: &str) -> Option<String> {
        if self.terminal_service.get_session(session_id).is_some() {
            return None;
        }
        let current = self.pane_records.current_id(session_id);
        (current != session_id).then_some(current)
    }

    /// An agent pane, not running here, whose recorded process is still alive.
    fn surviving_agent(&self, conversation: impl Fn(&str, &PaneRecord) -> bool) -> Option<String> {
        self.pane_continuity
            .records()
            .records
            .values()
            .find(|record| {
                record.kind == PaneKind::Agent
                    && record
                        .agent_type
                        .as_deref()
                        .is_some_and(|agent| conversation(agent, record))
                    && !self.session_is_live(&record.session_id)
                    && record.processes.iter().any(process_alive)
            })
            .map(|record| record.session_id.clone())
    }

    /// Refuses a start that would put a second agent on a conversation whose first one outlived
    /// its daemon. A launch that continues without naming one is matched by agent and directory.
    pub(crate) fn refuse_beside_survivor(
        &self,
        startup: Option<&TerminalStartup>,
        workspace_id: &str,
        worktree: Option<&WorktreeIdentity>,
    ) -> Result<(), SpawnError> {
        let named = |agent: &str, id: &str| {
            self.surviving_agent(|recorded, record| {
                same_agent_family(recorded, agent)
                    && record
                        .provider_session
                        .as_ref()
                        .is_some_and(|provider| provider.id.trim() == id.trim())
            })
        };
        let refusal = match startup {
            Some(TerminalStartup::AgentResume {
                agent_type,
                provider_session,
            }) => named(agent_type, &provider_session.id).map(|existing_session_id| {
                SpawnError::AgentSessionConflict {
                    agent_type: agent_type.trim().to_ascii_lowercase(),
                    provider_key: provider_session.key,
                    provider_id: provider_session.id.trim().to_string(),
                    existing_session_id,
                }
            }),
            Some(TerminalStartup::AgentContinue {
                agent_type,
                provider_session,
                ..
            }) => named(agent_type, &provider_session.id).map(|existing_session_id| {
                SpawnError::ContinueConflict {
                    existing_session_id,
                }
            }),
            Some(TerminalStartup::AgentLaunch { command, args, .. }) => {
                let agent = Path::new(command)
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .unwrap_or(command);
                if continues_latest(agent, args) {
                    self.surviving_agent(|recorded, record| {
                        same_agent_family(recorded, agent)
                            && record.workspace_id == workspace_id
                            && record.worktree.as_ref() == worktree
                    })
                    .map(|existing_session_id| SpawnError::ContinueConflict {
                        existing_session_id,
                    })
                } else {
                    None
                }
            }
            _ => None,
        };
        match refusal {
            None => Ok(()),
            // A restore must not show the survivor as a live session holding the conversation.
            Some(_) if RESTORE_SPAWN.try_with(|_| ()).is_ok() => {
                Err(SpawnError::Other(AGENT_PROCESS_SURVIVED.into()))
            }
            Some(error) => Err(error),
        }
    }

    /// The record of a pane that clients must still see although nothing runs it.
    fn processless_pane(&self, session_id: &str) -> Option<PaneRecord> {
        if self.terminal_service.get_session(session_id).is_some()
            || self.session_is_live(session_id)
        {
            return None;
        }
        match self.pane_records.get(session_id) {
            Some(record) => (record.replacement_id.is_none()
                && matches!(record.state, PaneState::Restoring | PaneState::NotRunning)
                && matches!(
                    record.continuity.state,
                    PaneContinuityState::Restoring
                        | PaneContinuityState::Interrupted
                        | PaneContinuityState::Failed
                ))
            .then_some(record),
            None => {
                self.recovery.orphan_continuity(session_id)?;
                // Gone once no layout names the leaf.
                unrecorded_pane(&self.pane_continuity, session_id)
            }
        }
    }

    pub(crate) fn processless_ids(&self) -> Vec<String> {
        let mut ids: BTreeSet<String> = self
            .pane_continuity
            .records()
            .records
            .keys()
            .cloned()
            .collect();
        ids.extend(self.recovery.orphan_ids());
        let pending: Vec<String> = self.ssh_documents.lock().pending.keys().cloned().collect();
        ids.into_iter()
            .filter(|id| self.processless_pane(id).is_some())
            .chain(pending)
            .collect()
    }

    /// The inventory row of a processless pane. Blocking.
    pub(crate) fn processless_session(
        &self,
        session_id: &str,
        epoch: Epoch,
        catalog: &Catalog,
    ) -> Option<Session> {
        let record = self.processless_pane(session_id)?;
        let row = catalog.workspaces.get(&record.workspace_id)?;
        let machine_id = crate::remote::auth::load_or_generate_machine_identity(
            self.machine_identity_dir.as_deref()?,
        )
        .ok()?
        .machine_id;
        let root = record
            .worktree
            .as_ref()
            .and_then(|identity| {
                self.workspace_service
                    .registry
                    .resolve_terminal_target(&record.workspace_id, Some(identity))
                    .ok()
                    .map(|(_, path)| path)
            })
            .unwrap_or_else(|| row.repo_root.clone());
        let cwd = match Path::new(&record.cwd).strip_prefix(&root) {
            Ok(relative) if !relative.as_os_str().is_empty() => {
                relative.to_string_lossy().replace('\\', "/")
            }
            Ok(_) => ".".into(),
            Err(_) if record.cwd.is_empty() => ".".into(),
            Err(_) => record.cwd.clone(),
        };
        Some(Session {
            title: None,
            agent_type: record.agent_type,
            target: RemoteTerminalTarget {
                machine_id,
                daemon_epoch: epoch,
                session_id: session_id.into(),
            },
            workspace_id: record.workspace_id,
            worktree: record.worktree.as_ref().map(wire_worktree),
            cwd,
            cols: record.cols,
            rows: record.rows,
            running: false,
            provider_session: record.provider_session,
            launch_provider_session: None,
            start_sequence: Epoch(0),
            end_sequence: Epoch(0),
            pid: None,
            thread_title: None,
            foreground: None,
            continuity: self.pane_continuity_of(session_id),
        })
    }

    /// The local `DescribeSession` answer for a processless pane.
    pub(crate) fn describe_processless(
        &self,
        session_id: &str,
        daemon_epoch: u64,
    ) -> Option<DaemonResponse> {
        let pending = self.ssh_documents.lock().pending.get(session_id).cloned();
        let (workspace_id, worktree, cwd, cols, rows, continuity) = match pending {
            Some(pane) => (
                pane.workspace_id,
                None,
                pane.cwd,
                pane.cols,
                pane.rows,
                pane.continuity,
            ),
            None => {
                let record = self.processless_pane(session_id)?;
                (
                    record.workspace_id,
                    record.worktree,
                    record.cwd,
                    record.cols,
                    record.rows,
                    self.pane_continuity_of(session_id),
                )
            }
        };
        Some(DaemonResponse::DescribeSessionOk {
            daemon_epoch: Some(daemon_epoch.to_string()),
            session: DaemonSessionDetails {
                session_id: session_id.into(),
                workspace_id: Some(workspace_id),
                worktree,
                cwd: (!cwd.is_empty()).then_some(cwd),
                cols,
                rows,
                running: false,
                start_sequence: None,
                end_sequence: None,
                last_output_age_ms: None,
                suspended: false,
                reader_paused: None,
                kernel_stopped: None,
                registry_suspended: None,
                suspension_source: None,
                incarnation: None,
                recovery_authority: None,
                is_paired_proxy: Some(false),
                generation: None,
                stream_attachments: None,
                target_epoch: None,
                continuity,
            },
        })
    }

    /// Adds `replacementSessionId` to a not-found answer about a replaced id.
    pub(crate) fn name_replacement(
        &self,
        mut response: DaemonResponse,
        session_id: &str,
    ) -> DaemonResponse {
        if let DaemonResponse::Error {
            details: Some(serde_json::Value::Object(details)),
            ..
        } = &mut response
        {
            if let Some(replacement) = self.replaced_session(session_id) {
                details.insert("replacementSessionId".into(), replacement.into());
            }
        }
        response
    }
}
