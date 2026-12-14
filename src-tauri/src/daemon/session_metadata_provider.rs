//! Agent reports are hints; only the PTY owner can admit provider metadata.
use crate::daemon::{
    protocol::{
        AgentProviderSession, AgentStateReport, AgentStateReportLine, DaemonRequest,
        DaemonResponse, TerminalStartup,
    },
    session_service::{DaemonSessionService, ProviderSessionClaimKey},
};
use crate::remote::companion_state::{CompanionState, CompanionStateStore, FileEditStamp};
use crate::remote::machine_protocol::{RemoteTerminalTarget, Session};
use crate::worktree::turn_snapshots::{
    global_turn_snapshot_recorder, TurnBoundaryKind, TurnDiffAvailability, TurnDiffSourceDto,
    TERMINAL_TURN_SOURCE_LABEL,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

/// Most file edits the companion state keeps per session; the oldest stamps fall off first.
pub(crate) const MAX_SESSION_FILE_EDITS: usize = 500;

/// What one agent report says beyond its activity: the files the agent edited, its last action,
/// and why its guard policy is degraded. All of it is bounded by
/// [`AgentStateReport::clamp_optional_fields`] before anything is kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AgentReportObservation {
    pub files: Vec<String>,
    pub last_action: Option<String>,
    pub degraded_policy_reason: Option<String>,
}

// The agent-state ingress (`daemon/server.rs` `parse_agent_state_line`) is the consumer.
impl AgentReportObservation {
    /// The bounded observation one report carries, or `None` when it carries none. Reports from
    /// older reporters have none of these fields.
    pub(crate) fn from_report(report: &AgentStateReport) -> Option<Self> {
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
pub(crate) fn record_session_file_edits(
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
pub(crate) async fn persist_session_file_edits(
    store_path: PathBuf,
    session_id: String,
    observation: &AgentReportObservation,
    now_ms: u64,
) -> Result<usize, String> {
    if observation.files.is_empty() {
        return Ok(0);
    }
    let files = observation.files.clone();
    crate::ipc::run_blocking(move || {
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
            .map_err(crate::ipc::IpcError::internal)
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
    pub(crate) async fn record_agent_report_line(
        line: AgentStateReportLine,
        store_path: Option<PathBuf>,
    ) -> Result<usize, String> {
        let AgentStateReportLine {
            report,
            guard_event,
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
pub(crate) fn strip_path_for_legacy_peer(mut report: AgentStateReport) -> AgentStateReport {
    if let Some(provider) = report.provider_session.as_mut() {
        provider.transcript_path = None;
    }
    report
}

/// Whether each pane is inside an agent turn, by the hook states it last reported.
static IN_TURN: LazyLock<parking_lot::Mutex<HashMap<String, bool>>> =
    LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

/// The turn edge one hook state marks for `session_id`. A hook reports `working` for its
/// `UserPromptSubmit` and again for every tool event of the same turn, so only the first
/// `working` or `blocked` after `idle` starts a turn, and only the `idle` of its `Stop` that
/// follows ends it. Updates the pane's turn state.
pub(crate) fn turn_edge(session_id: &str, state: &str) -> Option<TurnBoundaryKind> {
    let in_turn = match state {
        "working" | "blocked" => true,
        "idle" => false,
        _ => return None,
    };
    let previous = IN_TURN
        .lock()
        .insert(session_id.to_owned(), in_turn)
        .unwrap_or(false);
    match (previous, in_turn) {
        (false, true) => Some(TurnBoundaryKind::Start),
        (true, false) => Some(TurnBoundaryKind::End),
        _ => None,
    }
}

impl DaemonSessionService {
    /// Snapshots the pane's working tree at the turn edge an admitted hook state marks (see
    /// [`turn_edge`]). A pane this daemon does not own, or a checkout that cannot be snapshotted,
    /// records nothing; the snapshot runs git on the blocking pool.
    pub(crate) async fn record_turn_boundary(&self, session_id: &str, state: &str) {
        let Some(kind) = turn_edge(session_id, state) else {
            return;
        };
        let Some(cwd) = self
            .session_metadata
            .read()
            .get(session_id)
            .map(|meta| meta.cwd.clone())
        else {
            return;
        };
        if let Err(error) = global_turn_snapshot_recorder()
            .on_turn_boundary(session_id, &cwd, kind)
            .await
        {
            tracing::debug!(session_id, ?kind, %error, "Turn snapshot failed");
        }
    }

    /// The terminal turn sources of the checkout at `worktree_path` (canonical). A named session
    /// gives exactly one source, `Unavailable` unless it is this daemon's pane running in that
    /// checkout; with no session, every pane of this daemon in the checkout that recorded a turn
    /// gives one, or a single `Unavailable` source when none did. Reads memory only.
    pub(crate) fn turn_sources(
        &self,
        worktree_path: &Path,
        session_id: Option<&str>,
    ) -> Vec<TurnDiffSourceDto> {
        let recorder = global_turn_snapshot_recorder();
        let metadata = self.session_metadata.read();
        let in_checkout = |id: &str| {
            metadata
                .get(id)
                .is_some_and(|meta| meta.cwd.starts_with(worktree_path))
        };
        if let Some(id) = session_id {
            let availability = if in_checkout(id) {
                recorder.availability(id)
            } else {
                TurnDiffAvailability::no_boundary_signal()
            };
            return vec![TurnDiffSourceDto::new(
                TERMINAL_TURN_SOURCE_LABEL,
                availability,
            )];
        }
        let mut ids: Vec<&String> = metadata
            .keys()
            .filter(|id| in_checkout(id.as_str()))
            .collect();
        ids.sort();
        let recorded: Vec<TurnDiffAvailability> = ids
            .into_iter()
            .map(|id| recorder.availability(id))
            .filter(|availability| matches!(availability, TurnDiffAvailability::Available { .. }))
            .collect();
        match recorded.len() {
            0 => vec![TurnDiffSourceDto::new(
                TERMINAL_TURN_SOURCE_LABEL,
                TurnDiffAvailability::no_boundary_signal(),
            )],
            1 => recorded
                .into_iter()
                .map(|availability| {
                    TurnDiffSourceDto::new(TERMINAL_TURN_SOURCE_LABEL, availability)
                })
                .collect(),
            _ => recorded
                .into_iter()
                .enumerate()
                .map(|(index, availability)| {
                    TurnDiffSourceDto::new(
                        format!("{TERMINAL_TURN_SOURCE_LABEL} {}", index + 1),
                        availability,
                    )
                })
                .collect(),
        }
    }

    /// Local authenticated IPC only: no HTTP metadata mutation surface exists.
    pub async fn validate_machine_agent_report(
        self: &Arc<Self>,
        target: RemoteTerminalTarget,
        report: AgentStateReport,
    ) -> Result<Session, String> {
        if report.session_id != target.session_id {
            return Err("SESSION_OWNERSHIP_CHANGED".into());
        }
        if let Some(peer) = self
            .session_router
            .find_legacy_peer_for_session(&target.session_id)
        {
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
        crate::ipc::run_blocking(move || {
            owner
                .admit_agent_report(&target, &report)
                .map_err(crate::ipc::IpcError::internal)
        })
        .await
        .map_err(|error| error.to_string())
    }

    fn admit_agent_report(
        &self,
        target: &RemoteTerminalTarget,
        report: &AgentStateReport,
    ) -> Result<Session, String> {
        {
            let metadata = self.session_metadata.read();
            let session = metadata
                .get(&target.session_id)
                .and_then(|meta| meta.machine_session.as_ref())
                .ok_or("SESSION_NOT_FOUND")?;
            if session.target != *target {
                return Err("STALE_EPOCH".into());
            }
        }
        let agent = report.agent.as_deref().ok_or("AGENT_RESUME_UNSUPPORTED")?;
        if !crate::terminal::resume_cwd::machine_admits_agent(agent) {
            return Err("AGENT_RESUME_UNSUPPORTED".into());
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
        let owner = crate::ipc::agents::prove_pane_owner(pid);
        let owned_provider;
        let provider = if reported_provider.transcript_path.is_some() {
            // Nothing but an `mhc` owner justifies a path: that owner re-admits the report pathless
            // and proves the store against the pane's own cwd below. Any other owner keeps the
            // refusal, so a path is never accepted on the strength of the report alone.
            if !matches!(owner, crate::agent_detect::OwnerProof::Mhc) {
                return Err("AGENT_RESUME_INVALID".into());
            }
            owned_provider = AgentProviderSession {
                launcher: reported_provider.launcher,
                key: reported_provider.key,
                id: reported_provider.id.clone(),
                transcript_path: None,
            };
            &owned_provider
        } else {
            reported_provider
        };
        match crate::ipc::agents::discover_agent_session(pid, agent).and_then(|(found, source)| {
            crate::daemon::server::binding_discovery(agent, found, source)
        }) {
            Some(discovered) if provider.id != discovered => {
                return Err("AGENT_PROVIDER_MISMATCH".into());
            }
            Some(_) => {}
            // claude keeps no process-bound record of a fresh session (no open transcript, no id
            // in argv). Its proof is then the store-cwd check below, which it always gets because
            // it is not in MACHINE_RESUME_NO_CWD_PROOF.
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
        };
        let cwd = crate::ipc::terminal::process_cwd(pid).ok_or("CWD_UNAVAILABLE")?;
        if agent == "omo" {
            let transcript_cwd =
                crate::terminal::resume_cwd::resolve_agent_resume_cwd(Some(&startup))
                    .map_err(|_| "AGENT_TRANSCRIPT_UNVERIFIED")?
                    .ok_or("AGENT_TRANSCRIPT_UNVERIFIED")?;
            if std::fs::canonicalize(transcript_cwd).map_err(|_| "AGENT_TRANSCRIPT_UNVERIFIED")?
                != cwd
            {
                return Err("AGENT_CWD_MISMATCH".into());
            }
        } else if crate::terminal::resume_cwd::machine_spawn_admits_agent(agent) {
            // Every other family whose store records a cwd gets the same proof, read through the
            // resume-cwd lookup a remote spawn uses: the store record for this id must name the
            // pane's own directory. copilot is the exception: its store writes no cwd
            // (`MACHINE_RESUME_NO_CWD_PROOF`), so there is nothing to compare; it is published on
            // the process-discovery proof alone and a remote spawn of it stays refused.
            crate::terminal::resume_cwd::verify_machine_resume_cwd(agent, provider, &cwd)
                .map_err(|code| code.to_string())?;
        }
        let claim =
            ProviderSessionClaimKey::from_startup(Some(&startup)).ok_or("AGENT_RESUME_INVALID")?;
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

#[cfg(test)]
mod tests {
    use crate::terminal::resume_cwd::machine_admits_agent;

    #[test]
    fn only_the_first_working_after_idle_starts_a_turn_and_the_next_idle_ends_it() {
        use super::turn_edge;
        use crate::worktree::turn_snapshots::TurnBoundaryKind::{End, Start};
        let pane = "turn-edge-pane";
        let edges: Vec<_> = [
            "idle", "working", "working", "blocked", "working", "idle", "idle", "done", "blocked",
        ]
        .into_iter()
        .map(|state| turn_edge(pane, state))
        .collect();
        assert_eq!(
            edges,
            [
                None,
                Some(Start),
                None,
                None,
                None,
                Some(End),
                None,
                None,
                Some(Start)
            ]
        );
    }

    /// A path a pre-upgrade peer would reject must not reach it.
    ///
    /// The old peer still runs its own `AGENT_RESUME_INVALID` check on any path-bearing provider
    /// and has no process walk to justify the path, so forwarding the unmodified report turns a
    /// legitimate report into a refusal on exactly the route this fix exists to repair.
    #[test]
    fn a_forwarded_report_carries_no_path_for_a_legacy_peer() {
        let report = crate::daemon::protocol::AgentStateReport {
            session_id: "s".into(),
            state: "idle".into(),
            agent: Some("maho".into()),
            provider_session: Some(crate::daemon::protocol::AgentProviderSession {
                launcher: Some(crate::daemon::protocol::AgentLauncher::Mhc),
                key: crate::daemon::protocol::AgentProviderSessionKey::SessionId,
                id: "abc".into(),
                transcript_path: Some("/tmp/elsewhere/abc.jsonl".into()),
            }),
            detail: None,
            files: None,
            last_action: None,
            degraded_policy_reason: None,
            model: None,
        };
        let stripped = super::strip_path_for_legacy_peer(report);
        let provider = stripped.provider_session.expect("the provider survives");
        assert!(provider.transcript_path.is_none());
        // Everything a legacy peer does understand is untouched.
        assert_eq!(provider.id, "abc");
        assert_eq!(
            provider.launcher,
            Some(crate::daemon::protocol::AgentLauncher::Mhc)
        );
        assert_eq!(stripped.agent.as_deref(), Some("maho"));
    }

    /// The strip must not invent a provider on a report that carries none.
    #[test]
    fn a_forwarded_report_without_a_provider_stays_without_one() {
        let report = crate::daemon::protocol::AgentStateReport {
            session_id: "s".into(),
            state: "idle".into(),
            agent: None,
            provider_session: None,
            detail: None,
            files: None,
            last_action: None,
            degraded_policy_reason: None,
            model: None,
        };
        assert!(super::strip_path_for_legacy_peer(report)
            .provider_session
            .is_none());
    }

    #[test]
    fn machine_admission_covers_process_bound_discovery_only() {
        for agent in [
            "omo",
            "claude",
            "codex",
            "copilot",
            "cursor",
            "cursor-agent",
            "kimi",
            "gjc",
            "omp",
            "grok",
            "droid",
            "cline",
            "crush",
        ] {
            assert!(machine_admits_agent(agent), "{agent} must be admitted");
        }
        // CWD/newest-transcript guesses, and agents with no discovery adapter at all.
        for agent in ["antigravity", "opencode", "pi", "aider", ""] {
            assert!(
                !machine_admits_agent(agent),
                "{agent} must stay unsupported"
            );
        }
    }

    fn report_with(
        files: Option<Vec<String>>,
        last_action: Option<String>,
        degraded_policy_reason: Option<String>,
    ) -> crate::daemon::protocol::AgentStateReport {
        crate::daemon::protocol::AgentStateReport {
            session_id: "s".into(),
            state: "working".into(),
            agent: Some("claude".into()),
            provider_session: None,
            detail: None,
            files,
            last_action,
            degraded_policy_reason,
            model: None,
        }
    }

    #[test]
    fn a_report_observation_is_bounded_and_absent_for_older_reporters() {
        use super::AgentReportObservation;
        assert_eq!(
            AgentReportObservation::from_report(&report_with(None, None, None)),
            None
        );
        assert_eq!(
            AgentReportObservation::from_report(&report_with(
                Some(vec![" ".into()]),
                Some("  ".into()),
                None
            )),
            None
        );
        let mut files: Vec<String> = (0..40).map(|index| format!("src/f{index}.rs")).collect();
        files.insert(1, "src/f0.rs".into());
        let observation = AgentReportObservation::from_report(&report_with(
            Some(files),
            Some("x".repeat(900)),
            Some("SNAPSHOT_PARSE_ERROR".into()),
        ))
        .unwrap();
        // Clamped to the wire bound first, then de-duplicated.
        assert_eq!(
            observation.files.len(),
            crate::daemon::protocol::AGENT_STATE_REPORT_MAX_FILES - 1
        );
        assert_eq!(
            observation.files[..2],
            ["src/f0.rs".to_string(), "src/f1.rs".to_string()]
        );
        assert_eq!(
            observation.last_action.unwrap().chars().count(),
            crate::daemon::protocol::AGENT_STATE_REPORT_MAX_TEXT_CHARS
        );
        assert_eq!(
            observation.degraded_policy_reason.as_deref(),
            Some("SNAPSHOT_PARSE_ERROR")
        );
    }

    #[test]
    fn session_file_edits_keep_the_newest_five_hundred() {
        use super::{record_session_file_edits, MAX_SESSION_FILE_EDITS};
        let mut state = crate::remote::companion_state::CompanionState::default();
        assert_eq!(
            record_session_file_edits(&mut state, "s", &[], "token", 1),
            0
        );
        assert!(state.session_file_edits.is_empty(), "no edits, no entry");
        let first: Vec<String> = (0..MAX_SESSION_FILE_EDITS - 1)
            .map(|index| format!("old{index}.rs"))
            .collect();
        assert_eq!(
            record_session_file_edits(&mut state, "s", &first, "token", 1),
            first.len()
        );
        let latest = vec!["a.rs".to_string(), "b.rs".to_string(), "c.rs".to_string()];
        record_session_file_edits(&mut state, "s", &latest, "token-2", 2);
        record_session_file_edits(&mut state, "other", &latest, "token-3", 3);
        let edits = &state.session_file_edits["s"];
        assert_eq!(edits.len(), MAX_SESSION_FILE_EDITS);
        assert_eq!(edits[0].path, "old2.rs", "the two oldest stamps fell off");
        let last = edits.last().unwrap();
        assert_eq!(
            (
                last.path.as_str(),
                last.attribution_token.as_str(),
                last.edited_at_ms
            ),
            ("c.rs", "token-2", 2)
        );
        assert_eq!(
            state.session_file_edits["other"].len(),
            3,
            "sessions are bounded separately"
        );
    }

    #[tokio::test]
    async fn session_file_edits_persist_through_the_companion_store() {
        use super::{persist_session_file_edits, AgentReportObservation};
        use crate::remote::companion_state::CompanionStateStore;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("team-machine-state.v1.json");
        let observation = AgentReportObservation::from_report(&report_with(
            Some(vec!["src/auth.rs".into()]),
            Some("Edited auth.rs".into()),
            None,
        ))
        .unwrap();
        let added = persist_session_file_edits(path.clone(), "s".into(), &observation, 7)
            .await
            .unwrap();
        assert_eq!(added, 1);
        let stored = CompanionStateStore::open(path.clone())
            .unwrap()
            .snapshot()
            .unwrap();
        let stamp = &stored.session_file_edits["s"][0];
        assert_eq!(
            (stamp.path.as_str(), stamp.edited_at_ms),
            ("src/auth.rs", 7)
        );
        // The stamp names the session's own attribution token, so `ferryx why` can resolve it.
        assert!(crate::attribution::is_attribution_token(
            &stamp.attribution_token
        ));
        assert_eq!(
            stored.attribution_tokens[&stamp.attribution_token].session_id,
            "s"
        );
        let empty = AgentReportObservation {
            last_action: Some("Ran cargo test".into()),
            ..Default::default()
        };
        assert_eq!(
            persist_session_file_edits(path, "s".into(), &empty, 8)
                .await
                .unwrap(),
            0
        );
    }

    /// What the agent-state ingress hands over once a report's session resolves: the files are
    /// stamped (de-duplicated) into the companion store, and nothing is written without a store.
    #[tokio::test]
    async fn an_ingested_report_line_stamps_its_files_into_the_companion_store() {
        use crate::remote::companion_state::CompanionStateStore;
        let line: crate::daemon::protocol::AgentStateReportLine = serde_json::from_str(
            r#"{"type":"agentState","sessionId":"s","state":"working","files":["a.rs","a.rs","b.rs"],"lastAction":"Edited a.rs","guardEvent":{"eventId":"e","sessionId":"s","action":"deny","summary":"x","decidedAtMs":1}}"#,
        )
        .unwrap();
        assert!(line.guard_event.is_some());
        assert_eq!(line.report.last_action.as_deref(), Some("Edited a.rs"));
        assert_eq!(
            super::DaemonSessionService::record_agent_report_line(line.clone(), None).await,
            Ok(0)
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("team-machine-state.v1.json");
        assert_eq!(
            super::DaemonSessionService::record_agent_report_line(line, Some(path.clone())).await,
            Ok(2)
        );
        let stored = CompanionStateStore::open(path).unwrap().snapshot().unwrap();
        let paths: Vec<&str> = stored.session_file_edits["s"]
            .iter()
            .map(|stamp| stamp.path.as_str())
            .collect();
        assert_eq!(paths, ["a.rs", "b.rs"]);
    }
}
