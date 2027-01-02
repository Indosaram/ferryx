//! Agent reports are hints; only the PTY owner can admit provider metadata.
use crate::daemon::pane_continuity::store::PaneStoreError;
use crate::daemon::{
    pane_continuity::records::{AgentSighting, PaneObservation},
    protocol::{
        AgentStateReport, AgentStateReportLine, DaemonRequest, DaemonResponse, TerminalStartup,
    },
    session_service::{DaemonSessionService, ProviderSessionClaimKey},
};
use crate::remote::companion_state::{CompanionState, CompanionStateStore, FileEditStamp};
use crate::remote::machine_protocol::{RemoteTerminalTarget, Session};
use std::path::PathBuf;
use std::sync::Arc;

/// Most file edits the companion state keeps per session; the oldest stamps fall off first.
pub const MAX_SESSION_FILE_EDITS: usize = 500;

/// What one agent report says beyond its activity: the files the agent edited, its last action,
/// and why its guard policy is degraded. All of it is bounded by
/// [`AgentStateReport::clamp_optional_fields`] before anything is kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentReportObservation {
    pub files: Vec<String>,
    pub last_action: Option<String>,
    pub degraded_policy_reason: Option<String>,
}

// The agent-state ingress (`daemon/server.rs` `parse_agent_state_line`) is the consumer.
impl AgentReportObservation {
    /// The bounded observation one report carries, or `None` when it carries none. Reports from
    /// older reporters have none of these fields.
    pub fn from_report(report: &AgentStateReport) -> Option<Self> {
        let mut bounded = report.clone();
        bounded.clamp_optional_fields();
        let present = |text: Option<String>| text.filter(|text| !text.trim().is_empty());
        let mut files: Vec<String> = Vec::new();
        for file in bounded.files.unwrap_or_default() {
            if !file.trim().is_empty() && !files.contains(&file) {
                files.push(file);
            }
        }
        let observation = Self {
            files,
            last_action: present(bounded.last_action),
            degraded_policy_reason: present(bounded.degraded_policy_reason),
        };
        (observation != Self::default()).then_some(observation)
    }
}

/// Appends one report's edited files to the session's edit history, stamped `now_ms` and
/// attributed to `attribution_token`, keeping at most [`MAX_SESSION_FILE_EDITS`] per session.
/// Returns how many stamps were added.
pub fn record_session_file_edits(
    state: &mut CompanionState,
    session_id: &str,
    files: &[String],
    attribution_token: &str,
    now_ms: u64,
) -> usize {
    if files.is_empty() {
        return 0;
    }
    let edits = state
        .session_file_edits
        .entry(session_id.to_owned())
        .or_default();
    edits.extend(files.iter().map(|path| FileEditStamp {
        path: path.clone(),
        attribution_token: attribution_token.to_owned(),
        edited_at_ms: now_ms,
    }));
    let overflow = edits.len().saturating_sub(MAX_SESSION_FILE_EDITS);
    edits.drain(..overflow);
    files.len()
}

/// Persists [`record_session_file_edits`] into the companion store at `store_path`, attributed to
/// the session's own attribution token (issued on first use), on the blocking pool so the
/// caller's runtime thread never touches the file. A caller that must not wait spawns this.
pub async fn persist_session_file_edits(
    store_path: PathBuf,
    session_id: String,
    observation: &AgentReportObservation,
    now_ms: u64,
) -> Result<usize, String> {
    if observation.files.is_empty() {
        return Ok(0);
    }
    let files = observation.files.clone();
    ferryx_foundation::blocking::run_blocking(move || {
        CompanionStateStore::open(store_path)
            .and_then(|store| {
                store.update(now_ms, |state| {
                    let token =
                        crate::attribution::attribution_token_for(state, &session_id, now_ms);
                    Ok(record_session_file_edits(
                        state,
                        &session_id,
                        &files,
                        &token,
                        now_ms,
                    ))
                })
            })
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)
    })
    .await
    .map_err(|error| error.to_string())
}

impl DaemonSessionService {
    /// Keeps what one admitted agent-state line says beyond its activity: the guard decision goes
    /// to the log without its summary (the summary is the agent's own command text and may carry
    /// secrets), and the edited files are stamped into the companion store at `store_path` so
    /// `ferryx why` can attribute commits to the session. Returns how many file stamps were
    /// added; `None` for `store_path` (no data dir) records no files.
    pub async fn record_agent_report_line(
        line: AgentStateReportLine,
        store_path: Option<PathBuf>,
    ) -> Result<usize, String> {
        let AgentStateReportLine {
            report,
            guard_event,
            ..
        } = line;
        let observation = AgentReportObservation::from_report(&report);
        let session_id = report.session_id;
        if let Some(event) = guard_event.filter(|event| event.session_id == session_id) {
            tracing::info!(
                session_id = %session_id,
                event_id = %event.event_id,
                action = ?event.action,
                rule_id = ?event.rule_id,
                decided_at_ms = event.decided_at_ms,
                degraded_policy_reason = ?event.degraded_policy_reason,
                "Agent guard decision"
            );
        }
        let (Some(observation), Some(store_path)) = (observation, store_path) else {
            return Ok(0);
        };
        if let Some(reason) = observation.degraded_policy_reason.as_deref() {
            tracing::debug!(session_id = %session_id, reason, "Agent guard runs a degraded policy");
        }
        persist_session_file_edits(
            store_path,
            session_id,
            &observation,
            crate::agent_accounts::now_ms(),
        )
        .await
    }
}

/// Removes `transcript_path` before a `MachineSessionMetadata` request is forwarded.
///
/// A pre-upgrade peer rejects any path-bearing provider in its own admission (the old
/// `AGENT_RESUME_INVALID` check), and it has no process walk that could justify the path. An
/// upgraded owner is the only one allowed to see a path, so the forwarding side strips it here.
pub fn strip_path_for_legacy_peer(mut report: AgentStateReport) -> AgentStateReport {
    if let Some(provider) = report.provider_session.as_mut() {
        provider.transcript_path = None;
    }
    report
}

impl DaemonSessionService {
    /// Local authenticated IPC only: no HTTP metadata mutation surface exists.
    ///
    /// `launch_argv` says the report's provider session was read only from the agent's launch
    /// arguments. The answer then names the conversation the session already has, or that id when
    /// it has none, and nothing is recorded: the journal keeps learned conversations only.
    pub async fn validate_machine_agent_report(
        self: &Arc<Self>,
        target: RemoteTerminalTarget,
        report: AgentStateReport,
        launch_argv: bool,
    ) -> Result<Session, String> {
        if report.session_id != target.session_id {
            return Err("SESSION_OWNERSHIP_CHANGED".into());
        }
        if let Some(peer) = self
            .session_router
            .find_legacy_peer_for_session(&target.session_id)
        {
            // The peer's request cannot carry the mark, so it would record the id as learned.
            if launch_argv {
                return Err("MACHINE_OWNER_UNSUPPORTED".into());
            }
            let response = peer
                .send_request(&DaemonRequest::MachineSessionMetadata {
                    target: target.clone(),
                    report: strip_path_for_legacy_peer(report),
                })
                .await
                .map_err(|_| "HOST_UNAVAILABLE")?;
            return match response {
                DaemonResponse::MachineSessionDetailOk {
                    detail: crate::remote::machine_protocol::SessionDetail::Running { session },
                } if session.target == target => Ok(session),
                DaemonResponse::Error { message, .. } => Err(message),
                _ => Err("MACHINE_OWNER_UNSUPPORTED".into()),
            };
        }
        let owner = self.clone();
        let session = ferryx_foundation::blocking::run_blocking(move || {
            owner
                .admit_agent_report(&target, &report, launch_argv)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        .map_err(|error| error.to_string())?;
        // A learned conversation is on disk before the report is acknowledged.
        if !launch_argv {
            let learned = session.provider_session.is_some()
                && self.pane_records.get(&session.target.session_id).is_some();
            let written = self
                .pane_records
                .observe(vec![PaneObservation {
                    session_id: session.target.session_id.clone(),
                    agent_process: None,
                    cwd: Some(session.cwd.clone()),
                    size: None,
                    agent: session
                        .agent_type
                        .clone()
                        .map_or(AgentSighting::Unknown, AgentSighting::Live),
                    provider_session: session.provider_session.clone(),
                }])
                .await;
            if let Err(error) = written {
                // A draining predecessor admitted the report; its successor owns the records.
                if learned && !matches!(error, PaneStoreError::HandedOver) {
                    return Err(format!("PANE_RECORD_NOT_SAVED: {error}"));
                }
            }
        }
        Ok(session)
    }

    fn admit_agent_report(
        &self,
        target: &RemoteTerminalTarget,
        report: &AgentStateReport,
        launch_argv: bool,
    ) -> Result<Session, String> {
        let current = {
            let metadata = self.session_metadata.read();
            let session = metadata
                .get(&target.session_id)
                .and_then(|meta| meta.machine_session.as_ref())
                .ok_or("SESSION_NOT_FOUND")?;
            if session.target != *target {
                return Err("STALE_EPOCH".into());
            }
            session.clone()
        };
        let agent = report.agent.as_deref().ok_or("AGENT_RESUME_UNSUPPORTED")?;
        if !crate::terminal::resume_cwd::machine_admits_agent(agent) {
            return Err("AGENT_RESUME_UNSUPPORTED".into());
        }
        if launch_argv
            && current.provider_session.is_some()
            && current
                .agent_type
                .as_deref()
                .is_none_or(|known| crate::terminal::foreground::same_agent_family(known, agent))
        {
            return Ok(current);
        }
        let reported_provider = report
            .provider_session
            .as_ref()
            .ok_or("AGENT_RESUME_INVALID")?;
        let pty = self
            .terminal_service
            .get_session(&target.session_id)
            .ok_or("SESSION_EXPIRED")?;
        let pid = pty.pid().ok_or("SESSION_EXPIRED")?;
        // Derive the identity before judging the report, because the proof needs the PTY and a
        // path-bearing provider may be legitimate on a pane whose owner is `mhc` (a peer that could
        // not classify `maho` forwards the report unmodified).
        let owner = ferryx_scope::agent_discovery::prove_pane_owner(pid);
        let owned_by_mhc = matches!(owner, crate::agent_detect::OwnerProof::Mhc);
        let mut provider = reported_provider.clone();
        // Nothing but an mhc owner justifies a path: that owner re-admits the report pathless
        // and proves the store against the pane's own cwd below. Any other owner keeps the
        // refusal, so a path is never accepted on the strength of the report alone.
        if provider.transcript_path.take().is_some() && !owned_by_mhc {
            return Err("AGENT_RESUME_INVALID".into());
        }
        // The ingress proves no owner for a machine pane, so its report names no launcher. The proof
        // above does, and without it maho's conversations in omo's store are never searched.
        if agent == "maho" && owned_by_mhc {
            provider.launcher = Some(crate::daemon::protocol::AgentLauncher::Mhc);
        }
        let provider = &provider;
        let discovered = crate::terminal::resume_cwd::discovery_names_the_pane(agent)
            .then(|| ferryx_scope::agent_discovery::discover_agent_session(pid, agent))
            .flatten()
            .and_then(|(found, source)| {
                crate::daemon::server::binding_discovery(agent, found, source)
            });
        match discovered {
            Some(discovered) if provider.id != discovered => {
                return Err("AGENT_PROVIDER_MISMATCH".into());
            }
            Some(_) => {}
            // Agents without a process-bound session record (claude, antigravity, opencode, omp,
            // cline, crush) are proven by the store-cwd check below, which they always get because
            // none of them are in MACHINE_RESUME_NO_CWD_PROOF.
            None if crate::daemon::server::provider_has_no_process_bound_session(
                agent, provider,
            ) => {}
            None => return Err("AGENT_PROVIDER_UNVERIFIED".into()),
        }
        crate::terminal::shell::resolve_agent_resume_plan(agent, provider)
            .map_err(|_| "AGENT_RESUME_INVALID")?;
        let startup = TerminalStartup::AgentResume {
            agent_type: agent.into(),
            provider_session: provider.clone(),
            profile: None,
        };
        // Keep kernel `process_cwd(pid)` authoritative on Unix so untrusted PTY output (OSC 7)
        // cannot spoof `/` or introduce symlink mismatches against `canonicalize(transcript_cwd)`.
        // On Windows (where PEB CWD stays frozen at spawn), fall back to a canonicalized existing
        // OSC PWD directory when available.
        #[cfg(unix)]
        let cwd = ferryx_foundation::util::process_cwd(pid).ok_or("CWD_UNAVAILABLE")?;
        #[cfg(not(unix))]
        let cwd = self
            .terminal_service
            .output_hub()
            .session_pwd(&target.session_id)
            .and_then(|p| std::fs::canonicalize(p).ok())
            .filter(|p| p.is_dir())
            .or_else(|| ferryx_foundation::util::process_cwd(pid))
            .ok_or("CWD_UNAVAILABLE")?;
        if agent == "omo" {
            let transcript_cwd =
                crate::terminal::resume_cwd::resolve_agent_resume_cwd(Some(&startup))
                    .map_err(|_| "AGENT_TRANSCRIPT_UNVERIFIED")?
                    .ok_or("AGENT_TRANSCRIPT_UNVERIFIED")?;
            if !std::fs::canonicalize(transcript_cwd)
                .map_err(|_| "AGENT_TRANSCRIPT_UNVERIFIED")?
                .starts_with(&cwd)
            {
                return Err("AGENT_CWD_MISMATCH".into());
            }
        } else if crate::terminal::resume_cwd::machine_spawn_admits_agent(agent) {
            // Every other family whose store records a cwd gets the same proof, read through the
            // resume-cwd lookup a remote spawn uses: the store record for this id must name the
            // pane's own directory or a folder inside it. copilot is the exception: its store writes no cwd
            // (`MACHINE_RESUME_NO_CWD_PROOF`), so there is nothing to compare; it is published on
            // the process-discovery proof alone and a remote spawn of it stays refused.
            crate::terminal::resume_cwd::verify_machine_resume_cwd(
                agent, provider, &cwd, &cwd, None,
            )
            .map_err(|code| code.to_string())?;
        }
        let claim =
            ProviderSessionClaimKey::from_startup(Some(&startup)).ok_or("AGENT_RESUME_INVALID")?;
        if launch_argv {
            let claims = self.provider_session_claims.lock();
            if claims
                .get(&claim)
                .is_some_and(|owner| owner != &target.session_id)
            {
                return Err("AGENT_SESSION_CONFLICT".into());
            }
            return Ok(Session {
                agent_type: Some(agent.into()),
                provider_session: Some(provider.clone()),
                ..current
            });
        }
        // Revalidate after discovery; use the spawn/catalog lock order.
        let _workspace_gate = self.workspace_service.mutation_gate.lock();
        let previous = {
            let metadata = self.session_metadata.read();
            let meta = metadata.get(&target.session_id).ok_or("SESSION_EXPIRED")?;
            let session = meta.machine_session.as_ref().ok_or("SESSION_NOT_FOUND")?;
            if session.target != *target {
                return Err("STALE_EPOCH".into());
            }
            session.clone()
        };
        let mut updated = previous.clone();
        if !self
            .workspace_service
            .catalog
            .lock()
            .as_ref()
            .map_err(Clone::clone)?
            .workspaces
            .contains_key(&updated.workspace_id)
        {
            return Err("SESSION_OWNERSHIP_CHANGED".into());
        }
        updated.agent_type = Some(agent.into());
        updated.provider_session = Some(provider.clone());
        updated.cwd = cwd.to_str().ok_or("INVALID_PATH")?.into();
        if updated == previous {
            {
                let claims = self.provider_session_claims.lock();
                if claims
                    .get(&claim)
                    .is_some_and(|owner| owner != &target.session_id)
                {
                    return Err("AGENT_SESSION_CONFLICT".into());
                }
            }
            if !matches!(
                pty.state(),
                crate::terminal::PtySessionState::Running
                    | crate::terminal::PtySessionState::Starting
            ) {
                return Err("SESSION_EXPIRED".into());
            }
            let metadata = self.session_metadata.read();
            let meta = metadata.get(&target.session_id).ok_or("SESSION_EXPIRED")?;
            let session = meta.machine_session.as_ref().ok_or("SESSION_NOT_FOUND")?;
            if session.target != *target {
                return Err("STALE_EPOCH".into());
            }
            return Ok(session.clone());
        }
        {
            let claims = self.provider_session_claims.lock();
            if claims
                .get(&claim)
                .is_some_and(|owner| owner != &target.session_id)
            {
                return Err("AGENT_SESSION_CONFLICT".into());
            }
        }
        if !matches!(
            pty.state(),
            crate::terminal::PtySessionState::Running | crate::terminal::PtySessionState::Starting
        ) {
            return Err("SESSION_EXPIRED".into());
        }
        let Some((committed, revision)) = self
            .workspace_service
            .journal
            .update_session_metadata(&updated)?
        else {
            let metadata = self.session_metadata.read();
            let meta = metadata.get(&target.session_id).ok_or("SESSION_EXPIRED")?;
            let session = meta.machine_session.as_ref().ok_or("SESSION_NOT_FOUND")?;
            if session.target != *target {
                return Err("STALE_EPOCH".into());
            }
            return Ok(session.clone());
        };
        let metadata = self.session_metadata.read();
        let meta = metadata.get(&target.session_id).ok_or("SESSION_EXPIRED")?;
        let session = meta.machine_session.as_ref().ok_or("SESSION_NOT_FOUND")?;
        if session.target != *target {
            return Err("STALE_EPOCH".into());
        }
        if meta.workspace_id != committed.workspace_id
            || meta.worktree.as_ref().map(|w| (&w.ws_id, &w.slug))
                != committed.worktree.as_ref().map(|w| (&w.ws_id, &w.slug))
        {
            return Err("SESSION_OWNERSHIP_CHANGED".into());
        }
        drop(metadata);
        if !matches!(
            pty.state(),
            crate::terminal::PtySessionState::Starting | crate::terminal::PtySessionState::Running
        ) {
            return Err("SESSION_EXPIRED".into());
        }
        {
            let mut metadata = self.session_metadata.write();
            let meta = metadata
                .get_mut(&target.session_id)
                .ok_or("SESSION_EXPIRED")?;
            let session = meta.machine_session.as_mut().ok_or("SESSION_NOT_FOUND")?;
            if session.target != *target {
                return Err("STALE_EPOCH".into());
            }
            if !matches!(
                pty.state(),
                crate::terminal::PtySessionState::Running
                    | crate::terminal::PtySessionState::Starting
            ) {
                return Err("SESSION_EXPIRED".into());
            }
            let mut claims = self.provider_session_claims.lock();
            if claims
                .get(&claim)
                .is_some_and(|owner| owner != &target.session_id)
            {
                return Err("AGENT_SESSION_CONFLICT".into());
            }
            if let Some(previous) = &meta.provider_claim {
                claims.remove(previous);
            }
            claims.insert(claim.clone(), target.session_id.clone());
            meta.provider_claim = Some(claim);
            meta.cwd = cwd.clone();
            *session = committed.clone();
        }
        self.workspace_service.machine_events.publish_revision(
            revision.0,
            "sessionMetadataChanged",
            Some(&committed.workspace_id),
            Some(&target.session_id),
            serde_json::json!(committed),
        );
        Ok(committed)
    }
}
