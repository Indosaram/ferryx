//! What clients see of panes that have no process: the id that replaced a lost session, and the
//! rows of panes being restored, interrupted or failed, including layout leaves without a record.

use super::shell::unrecorded_pane;
use super::store::{PaneRecord, PaneState};
use crate::daemon::protocol::{DaemonResponse, DaemonSessionDetails, PaneContinuityState};
use crate::daemon::session_service::{wire_worktree, DaemonSessionService};
use crate::remote::machine_protocol::{RemoteTerminalTarget, Session};
use crate::remote::workspace_catalog::Catalog;
use crate::scoped_contracts::Epoch;
use std::{collections::BTreeSet, path::Path};

impl DaemonSessionService {
    /// The id that replaced a lost session. `None` while `session_id` itself has a PTY.
    pub fn replaced_session(&self, session_id: &str) -> Option<String> {
        if self.terminal_service.get_session(session_id).is_some() {
            return None;
        }
        let current = self.pane_records.current_id(session_id);
        (current != session_id).then_some(current)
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
