//! What clients see of panes that have no process: the id that replaced a lost session, and the
//! rows of panes being restored, interrupted or failed, including layout leaves without a record.

use super::generation::OLDER_VERSION_RAN;
use super::records::{awaits_exit, client_view, current_id_in, endable};
use super::recovery::{
    exit_may_return, living_agent, process_alive, Unlisted, REASON_PROCESS_SURVIVED,
};
use super::shell::unrecorded_pane;
use super::store::{PaneKind, PaneProcess, PaneRecord, PaneState};
use crate::daemon::protocol::{
    DaemonResponse, DaemonSessionDetails, PaneContinuity, PaneContinuityState, TerminalStartup,
};
use crate::daemon::session_service::{
    command_name, launched_conversation, wire_worktree, DaemonSessionService, SpawnError,
    RESTORE_SPAWN,
};
use crate::remote::machine_protocol::{RemoteTerminalTarget, Session, SessionDetail};
use crate::remote::workspace_catalog::Catalog;
use crate::scoped_contracts::Epoch;
use crate::terminal::foreground::same_agent_family;
use crate::worktree::WorktreeIdentity;
use ferryx_foundation::util::process_exit::{ExitObservation, ExitWatch};
use ferryx_remote_gateway::machine_backend::EndedPane;
use futures_util::StreamExt as _;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::{path::Path, time::Duration};
use tokio::time::Instant;

/// How long a start waits for the agent of a pane closed just before to exit.
const CLOSING_AGENT_EXIT_BOUND: Duration = Duration::from_secs(5);

/// How a restore is told that the conversation's agent is still running.
pub(super) const AGENT_PROCESS_SURVIVED: &str = "AGENT_PROCESS_SURVIVED";

/// How a restore is told that nobody can see whether that agent is.
pub(super) const PROCESSES_UNLISTED: &str = "PROCESSES_UNLISTED";

/// Ends each process, signalled only while its pid and start time match; one that does not end
/// fails the close.
pub(crate) async fn end_processes(processes: Vec<PaneProcess>) -> Result<(), String> {
    processes
        .into_iter()
        .map(end_process)
        .collect::<futures_util::stream::FuturesUnordered<_>>()
        .collect::<Vec<Result<(), String>>>()
        .await
        .into_iter()
        .collect()
}

/// SIGTERM, then SIGKILL, each given [`CLOSING_AGENT_EXIT_BOUND`] to take effect.
async fn end_process(process: PaneProcess) -> Result<(), String> {
    let failed = || {
        format!(
            "SURVIVOR_NOT_ENDED: process {} is still running",
            process.pid
        )
    };
    #[cfg(unix)]
    for signal in [libc::SIGTERM, libc::SIGKILL] {
        let watch = ExitWatch::observe(process.pid).map_err(|_| failed())?;
        // Checked after the watch is armed, so both name the same process.
        if !process_alive(&process) {
            return Ok(());
        }
        // SAFETY: kill takes plain integers.
        if unsafe { libc::kill(process.pid as libc::pid_t, signal) } != 0 {
            break;
        }
        match watch {
            ExitObservation::Exited => return Ok(()),
            ExitObservation::Watch(watch) => {
                if tokio::time::timeout(CLOSING_AGENT_EXIT_BOUND, watch.exited())
                    .await
                    .is_ok()
                {
                    return Ok(());
                }
            }
            ExitObservation::Unsupported => break,
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, TerminateProcess, PROCESS_TERMINATE,
        };
        // The watch holds the process, so its pid cannot name another one until it is dropped.
        let watch = ExitWatch::observe(process.pid).map_err(|_| failed())?;
        if !process_alive(&process) {
            return Ok(());
        }
        // SAFETY: plain integers; the handle is checked and closed once.
        let terminated = unsafe {
            let handle = OpenProcess(PROCESS_TERMINATE, 0, process.pid);
            !handle.is_null() && {
                let terminated = TerminateProcess(handle, 1) != 0;
                CloseHandle(handle);
                terminated
            }
        };
        if let (true, ExitObservation::Watch(watch)) = (terminated, watch) {
            if tokio::time::timeout(CLOSING_AGENT_EXIT_BOUND, watch.exited())
                .await
                .is_ok()
            {
                return Ok(());
            }
        }
    }
    if process_alive(&process) {
        Err(failed())
    } else {
        Ok(())
    }
}

/// Whether launch arguments resume the latest conversation instead of naming one.
fn continues_latest(agent: &str, args: &[String]) -> bool {
    args.iter().any(|arg| {
        arg == "--continue"
            || (arg == "-c" && same_agent_family(agent, "claude"))
            || (arg == "--last" && same_agent_family(agent, "codex"))
    })
}

impl DaemonSessionService {
    /// The workspace of a pane kept without a process: restoring, or ended and retryable.
    pub fn held_pane_workspace(&self, session_id: &str) -> Option<String> {
        let record = client_view(self.pane_records.get(session_id)?);
        matches!(record.state, PaneState::Restoring | PaneState::NotRunning)
            .then_some(record.workspace_id)
    }

    /// The end the pane records hold for the pane that now stands for `session_id`, restored
    /// from it or pointed at; `None` for a pane they do not know.
    pub fn ended_pane(&self, session_id: &str) -> Option<EndedPane> {
        self.ended_pane_in(&self.pane_records.view(), session_id)
    }

    /// Those of `ids`, and the panes that stand for them now, that ended for good. Reads the records
    /// once for all. Blocking.
    pub(crate) fn finally_ended<'a>(&self, ids: impl Iterator<Item = &'a str>) -> HashSet<String> {
        let records = self.pane_records.view();
        ids.flat_map(|id| [id.to_owned(), current_id_in(&records, id)])
            .filter(|id| {
                self.ended_pane_in(&records, id)
                    .is_some_and(|end| !end.may_return)
            })
            .collect()
    }

    fn ended_pane_in(
        &self,
        records: &BTreeMap<String, PaneRecord>,
        session_id: &str,
    ) -> Option<EndedPane> {
        let mut current = current_id_in(records, session_id);
        // A closed pane stays closed, whatever it had been pointed at.
        if self.pane_is_closed(session_id) {
            current = session_id.to_owned();
        }
        let record = self.pane_records.get(&current)?;
        match record.state {
            PaneState::Closed => Some(EndedPane {
                end: "closed",
                may_return: false,
            }),
            PaneState::Exited if !self.exit_is_provisional(&current) => Some(EndedPane {
                end: "exited",
                may_return: self.pane_may_return(&current, record.exit_code),
            }),
            _ => None,
        }
    }

    /// Whether a session without a process may come back; a phone shows an expired one as ended.
    pub(crate) fn expiry_is_provisional(&self, session_id: &str) -> bool {
        match self.pane_records.get(session_id).map(|record| record.state) {
            Some(PaneState::Exited) => self.exit_is_provisional(session_id),
            // An exit during the shutdown is not recorded.
            Some(PaneState::Running) => self.pane_records.is_stopping(),
            _ => false,
        }
    }

    /// Whether a later start can offer an ended pane again. One a person closed never returns, also
    /// when its process had crashed before.
    fn pane_may_return(&self, session_id: &str, code: Option<i32>) -> bool {
        let closed = self
            .pane_records
            .get(session_id)
            .is_some_and(|record| matches!(record.state, PaneState::Closing | PaneState::Closed));
        !closed && exit_may_return(code)
    }

    /// Says in the answer about one session whether its end is final.
    pub(crate) fn tell_may_return(&self, mut detail: SessionDetail) -> SessionDetail {
        if let SessionDetail::Exited { session, exit } = &mut detail {
            let continuity = session.continuity.get_or_insert(PaneContinuity {
                state: PaneContinuityState::None,
                owned: true,
                recovered_from: None,
                reason: None,
                awaits_tab_in: None,
                unclaimed: false,
                background: false,
                may_return: None,
            });
            continuity.may_return =
                Some(self.pane_may_return(&session.target.session_id, exit.code));
        }
        detail
    }

    /// Whether recovery may still take over a pane that has an exit on record: the plan, or the
    /// next start while this daemon stops, can turn one that ended with the machine into a
    /// retryable one. Neither judges an exit this daemon saw itself.
    pub(crate) fn exit_is_provisional(&self, session_id: &str) -> bool {
        // Read before the record: a plan that is written meanwhile shows in its state.
        let stopping = self.pane_records.is_stopping();
        let undecided = stopping || self.recovery_unplanned();
        let state = self.pane_records.get(session_id).map(|record| record.state);
        match state {
            Some(PaneState::Closed | PaneState::Closing) => false,
            // Recovery has taken it over.
            Some(PaneState::Restoring | PaneState::NotRunning) => true,
            // A layout can still name a pane that has no record.
            Some(PaneState::Running | PaneState::Exited | PaneState::Hibernated) | None => {
                undecided && (stopping || !self.pane_records.ended_here(session_id))
            }
        }
    }

    /// What another machine is told of a session with an exit in the machine journal, which does
    /// not know what recovery makes of it. A sleeping pane has no process but did not end.
    pub(crate) fn judged_exit(&self, detail: SessionDetail) -> Result<SessionDetail, String> {
        let SessionDetail::Exited { session, .. } = &detail else {
            return Ok(detail);
        };
        let id = &session.target.session_id;
        if self.exit_is_provisional(id) {
            return Err("MACHINE_SERVICE_UNAVAILABLE".into());
        }
        let asleep = self
            .pane_records
            .get(id)
            .is_some_and(|record| record.state == PaneState::Hibernated);
        if asleep {
            return Ok(SessionDetail::Expired {
                target: session.target.clone(),
            });
        }
        Ok(detail)
    }

    /// The id that replaced a lost session. `None` while `session_id` itself has a PTY.
    pub fn replaced_session(&self, session_id: &str) -> Option<String> {
        if self.terminal_service.get_session(session_id).is_some() {
            return None;
        }
        let current = self.pane_records.current_id(session_id);
        (current != session_id).then_some(current)
    }

    /// [`Self::replaced_session`] for another machine: a replacement nothing here has heard of
    /// is not named, or its asker would wait for it for ever.
    pub(crate) fn known_replacement(&self, session_id: &str) -> Option<String> {
        if self.pane_is_closed(session_id) {
            return None;
        }
        self.replaced_session(session_id).filter(|current| {
            self.terminal_service.get_session(current).is_some()
                || self.session_is_live(current)
                || self
                    .router()
                    .find_legacy_peer_for_session(current)
                    .is_some()
                || self.pane_records.get(current).is_some()
        })
    }

    fn pane_is_closed(&self, session_id: &str) -> bool {
        self.pane_records
            .get(session_id)
            .is_some_and(|record| record.state == PaneState::Closed)
    }

    /// Agent panes, not running here, whose recorded process is still alive and on the
    /// conversation `startup` would run. A launch that continues without naming one is matched
    /// by agent and directory. A pane whose live replacement holds the conversation's claim is not
    /// one: that claim guards it, and Windows would take that agent for the old pane's.
    fn surviving_agents(
        &self,
        startup: Option<&TerminalStartup>,
        workspace_id: &str,
        worktree: Option<&WorktreeIdentity>,
    ) -> Vec<PaneRecord> {
        let launched;
        let (agent, conversation) = match startup {
            Some(
                TerminalStartup::AgentResume {
                    agent_type,
                    provider_session,
                    ..
                }
                | TerminalStartup::AgentContinue {
                    agent_type,
                    provider_session,
                    ..
                },
            ) => (agent_type.as_str(), Some(provider_session.id.trim())),
            Some(TerminalStartup::AgentLaunch { command, args, .. }) => {
                launched = launched_conversation(command, args);
                match &launched {
                    Some((agent, id)) => (*agent, Some(id.as_str())),
                    None => {
                        let agent = command_name(command);
                        if !continues_latest(agent, args) {
                            return Vec::new();
                        }
                        (agent, None)
                    }
                }
            }
            _ => return Vec::new(),
        };
        self.pane_continuity
            .records()
            .records
            .values()
            .filter(|record| {
                record.kind == PaneKind::Agent
                    && record
                        .agent_type
                        .as_deref()
                        .is_some_and(|recorded| same_agent_family(recorded, agent))
                    && match conversation {
                        Some(id) => record
                            .provider_session
                            .as_ref()
                            .is_some_and(|provider| provider.id.trim() == id),
                        None => {
                            record.workspace_id == workspace_id
                                && record.worktree.as_ref() == worktree
                        }
                    }
                    && !self.session_is_live(&record.session_id)
                    && !self.runs_as_its_replacement(record)
            })
            .cloned()
            .collect()
    }

    fn runs_as_its_replacement(&self, record: &PaneRecord) -> bool {
        let current = self.pane_records.current_id(&record.session_id);
        let Some(conversation) = record.provider_session.as_ref() else {
            return false;
        };
        if current == record.session_id || !self.session_is_live(&current) {
            return false;
        }
        // The harness that switches claims off has none to look for.
        #[cfg(feature = "test-support")]
        if crate::daemon::session_service::resume_claims_are_off() {
            return true;
        }
        self.provider_session_claims
            .lock()
            .iter()
            .any(|(claim, owner)| {
                *owner == current && claim.conversation().trim() == conversation.id.trim()
            })
    }

    /// Waits, briefly, for the agents of panes this daemon is closing or has closed to exit, so
    /// that restarting a pane does not trip over the process it just ended. Returns the processes
    /// seen to exit; a child not reaped yet still looks alive. Call it holding no spawn gate.
    pub(crate) async fn await_closing_agents(
        &self,
        startup: Option<&TerminalStartup>,
        workspace_id: &str,
        worktree: Option<&WorktreeIdentity>,
        deadline: Option<Instant>,
    ) -> Vec<PaneProcess> {
        let closing: Vec<PaneProcess> = self
            .surviving_agents(startup, workspace_id, worktree)
            .into_iter()
            .filter(|record| {
                matches!(record.state, PaneState::Closing | PaneState::Closed)
                    // This daemon never had that process to end.
                    && record.continuity.reason.as_deref() != Some(REASON_PROCESS_SURVIVED)
            })
            .flat_map(|record| record.processes)
            .filter(process_alive)
            .collect();
        let mut exited = Vec::new();
        if closing.is_empty() {
            return exited;
        }
        let bound = Instant::now() + CLOSING_AGENT_EXIT_BOUND;
        let bound = deadline.map_or(bound, |deadline| deadline.min(bound));
        #[cfg(feature = "test-support")]
        {
            let probe = self.workspace_service.transaction_probe.read().clone();
            if let Some(probe) = probe {
                probe("sessionAwaitingClosingAgent");
            }
        }
        for process in closing {
            // A process that cannot be observed is left to the refusal.
            let gone = match ExitWatch::observe(process.pid) {
                Ok(ExitObservation::Exited) => true,
                // Read again once watching, in case the pid was reused before.
                Ok(ExitObservation::Watch(watch)) => {
                    !process_alive(&process)
                        || matches!(
                            tokio::time::timeout_at(bound, watch.exited()).await,
                            Ok(Ok(()))
                        )
                }
                Ok(ExitObservation::Unsupported) | Err(_) => !process_alive(&process),
            };
            if gone {
                exited.push(process);
            }
        }
        exited
    }

    /// Refuses a start that would put a second agent on a conversation whose first one still
    /// runs without a session here. `exited` holds processes already seen to end.
    pub(crate) async fn refuse_beside_survivor(
        &self,
        startup: Option<&TerminalStartup>,
        workspace_id: &str,
        worktree: Option<&WorktreeIdentity>,
        exited: &[PaneProcess],
    ) -> Result<(), SpawnError> {
        let candidates = self.surviving_agents(startup, workspace_id, worktree);
        if candidates.is_empty() {
            return Ok(());
        }
        let exited = exited.to_vec();
        let listing = self.recovery.listing();
        let survivor = ferryx_foundation::task::spawn_blocking(move || {
            for mut record in candidates {
                // Kept at index 0 so that the rest still count as recorded agents.
                for process in &mut record.processes {
                    if exited.contains(process) {
                        process.start_time = Some(0);
                    }
                }
                if let Some((process, command)) = living_agent(&record, &listing)? {
                    return Ok(Some((record.session_id, process.pid, command)));
                }
            }
            Ok::<_, Unlisted>(None)
        })
        .await
        .map_err(|error| SpawnError::Other(error.to_string()))?;
        let restoring = RESTORE_SPAWN.try_with(|_| ()).is_ok();
        let Ok(survivor) = survivor else {
            let code = if restoring {
                PROCESSES_UNLISTED
            } else {
                "MACHINE_SERVICE_UNAVAILABLE"
            };
            return Err(SpawnError::Other(code.into()));
        };
        let Some((existing_session_id, pid, command)) = survivor else {
            return Ok(());
        };
        // A restore must not show the survivor as a live session holding the conversation.
        if restoring {
            return Err(SpawnError::Other(AGENT_PROCESS_SURVIVED.into()));
        }
        let names_it = match startup {
            Some(TerminalStartup::AgentResume { .. }) => true,
            Some(TerminalStartup::AgentLaunch { command, args, .. }) => {
                launched_conversation(command, args).is_some()
            }
            _ => false,
        };
        Err(SpawnError::AgentSurvived {
            continued: !names_it,
            existing_session_id,
            pid,
            command: command.unwrap_or_else(|| "unknown command".into()),
        })
    }

    /// What still runs of an interrupted pane whose processes this daemon does not hold.
    pub(crate) async fn survivors(&self, session_id: &str) -> Result<Vec<PaneProcess>, String> {
        let Some(mut record) = self.pane_records.get(session_id).filter(|record| {
            (awaits_exit(record)
                || record.state == PaneState::NotRunning
                    && matches!(
                        record.continuity.reason.as_deref(),
                        Some(REASON_PROCESS_SURVIVED | OLDER_VERSION_RAN)
                    ))
                && !self.session_is_live(&record.session_id)
        }) else {
            return Ok(Vec::new());
        };
        let live: Vec<PaneProcess> = self
            .pane_records
            .view()
            .into_iter()
            .filter(|(id, _)| self.session_is_live(id))
            .flat_map(|(_, record)| record.processes)
            .collect();
        let listing = self.recovery.listing();
        let processes = ferryx_foundation::task::spawn_blocking(move || {
            // An agent missed here keeps refusing a resume through the closed record.
            if let Ok(Some((found, _))) = living_agent(&record, &listing) {
                // A Windows match by command line may belong to anyone: never ended.
                if cfg!(unix) && !record.processes.contains(&found) {
                    record.processes.push(found);
                }
            }
            record.processes
        })
        .await
        .map_err(|error| error.to_string())?;
        Ok(endable(processes, &live)
            .into_iter()
            .filter(|process| process.start_time.is_some() && process_alive(process))
            .collect())
    }

    /// The survivors a close has to end first; none once it has ended them.
    pub(crate) async fn survivors_to_end(
        &self,
        session_id: &str,
        ended: bool,
    ) -> Result<Option<Vec<PaneProcess>>, String> {
        if ended {
            return Ok(None);
        }
        let current = self.pane_records.closable_id(session_id);
        let survivors = self.survivors(&current).await?;
        Ok((!survivors.is_empty()).then_some(survivors))
    }

    /// Ends what still runs of an interrupted pane the user closes.
    pub(crate) async fn end_survivor(&self, session_id: &str) -> Result<(), String> {
        end_processes(self.survivors(session_id).await?).await
    }

    /// The record of a pane that clients must still see although nothing runs it.
    fn processless_pane(&self, session_id: &str) -> Option<PaneRecord> {
        if self.terminal_service.get_session(session_id).is_some()
            || self.session_is_live(session_id)
        {
            return None;
        }
        let mut pane = self.pane_records.get(session_id);
        // Nothing has been judged yet: a pane whose process is gone is still to be restored.
        if self.recovery_unplanned() {
            if let Some(record) = pane
                .as_mut()
                .filter(|record| record.state == PaneState::Running)
            {
                record.state = PaneState::Restoring;
                record.continuity.state = PaneContinuityState::Restoring;
            }
        }
        match pane.map(client_view) {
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

    /// The continuity of a processless row: what [`Self::processless_pane`] judged, which can
    /// be ahead of the stored record.
    fn processless_continuity(
        &self,
        session_id: &str,
        judged: &PaneRecord,
    ) -> Option<PaneContinuity> {
        let mut continuity = self.pane_continuity_of(session_id)?;
        if self.pane_records.get(session_id).is_some() {
            continuity.state = judged.continuity.state;
            if continuity.reason.as_deref() != Some("notSaved") {
                continuity.reason.clone_from(&judged.continuity.reason);
            }
        }
        Some(continuity)
    }

    /// For a plan written after clients were served: their rows still say `restoring`.
    pub(super) fn publish_processless_panes(&self) {
        for id in self.processless_ids() {
            if let Some(pane) = self.processless_pane(&id) {
                self.publish_pane_change(&pane.workspace_id, &id);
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
        let continuity = self.processless_continuity(session_id, &record);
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
            tab_name: None,
            foreground: None,
            continuity,
        })
    }

    /// The local `DescribeSession` answer for a processless pane.
    pub(crate) fn describe_processless(
        &self,
        session_id: &str,
        daemon_epoch: u64,
    ) -> Option<DaemonResponse> {
        let pending = self.ssh_documents.lock().pending.get(session_id).cloned();
        let (
            workspace_id,
            worktree,
            cwd,
            cols,
            rows,
            continuity,
            agent_type,
            provider_session,
            agent_released,
        ) = match pending {
            Some(pane) => (
                pane.workspace_id,
                None,
                pane.cwd,
                pane.cols,
                pane.rows,
                pane.continuity,
                None,
                None,
                None,
            ),
            None => {
                let record = self.processless_pane(session_id)?;
                let continuity = self.processless_continuity(session_id, &record);
                let (agent_type, provider_session, agent_released) =
                    if record.agent_ended_at_ms.is_some() {
                        (None, None, Some(true))
                    } else if record.agent_type.is_some() || record.provider_session.is_some() {
                        (record.agent_type, record.provider_session, Some(false))
                    } else {
                        (None, None, None)
                    };
                (
                    record.workspace_id,
                    record.worktree,
                    record.cwd,
                    record.cols,
                    record.rows,
                    continuity,
                    agent_type,
                    provider_session,
                    agent_released,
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
                agent_type,
                provider_session,
                agent_released,
            },
        })
    }

    /// Adds what the records hold to a not-found answer: `paneEnded`, else `replacementSessionId`,
    /// else `paneRecord`: `hibernated` for a sleeping pane, `none` for one they do not know.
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
            // A recorded end outranks a replacement: no list names an ended pane.
            if let Some(end) = self.ended_pane(session_id) {
                end.describe(details);
            } else if let Some(replacement) = self.replaced_session(session_id) {
                details.insert("replacementSessionId".into(), replacement.into());
            } else {
                let current = self.pane_records.current_id(session_id);
                let record = match self.pane_records.get(&current) {
                    Some(record) if record.state == PaneState::Hibernated => Some("hibernated"),
                    Some(_) => None,
                    // Until the earlier panes have been looked at, a missing record proves nothing.
                    None => (!self.recovery_unplanned()).then_some("none"),
                };
                if let Some(record) = record {
                    details.insert("paneRecord".into(), record.into());
                }
            }
        }
        response
    }
}
