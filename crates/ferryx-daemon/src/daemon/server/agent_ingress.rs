//! Agent-state ingress: report parsing, identity admission and the listener.

use super::*;

/// One parsed agent-state ingress report: session id, state, agent, provider session, detail.
pub(super) type AgentStateIngressReport = (
    String,
    String,
    Option<String>,
    Option<AgentProviderSession>,
    Option<String>,
);

/// Agents whose built-in herdr reporter Ferryx accepts on the agent-state socket. Every pane gets
/// `HERDR_ENV`, so any herdr-aware agent may report there; only an agent named here, and measured
/// to send the `pane.report_agent` envelope, is turned into state. crush: `internal/herdr/client.go`.
#[cfg(any(unix, feature = "test-support"))]
pub(super) const HERDR_REPORTING_AGENTS: &[&str] = &["crush"];

/// Translates one herdr `pane.report_agent` request into Ferryx's agent-state report.
///
/// The pane id is the Ferryx session id (`HERDR_PANE_ID` is set to `FERRYX_SESSION_ID`), and a
/// non-empty `agent_session_id` is the provider session the agent resumes with. `pane.release_agent`
/// carries no state and is not translated: publishing `idle` on release would replace the retained
/// provider session, and the foreground watcher already releases a pane whose agent exited.
#[cfg(any(unix, feature = "test-support"))]
pub(super) fn translate_herdr_report(line: &str) -> Option<AgentStateReport> {
    let value: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    if value.get("method")?.as_str()? != "pane.report_agent" {
        return None;
    }
    let params = value.get("params")?;
    let agent = params.get("agent")?.as_str()?.trim().to_ascii_lowercase();
    if !HERDR_REPORTING_AGENTS.contains(&agent.as_str()) {
        return None;
    }
    let session_id = params.get("pane_id")?.as_str()?.trim();
    if session_id.is_empty() {
        return None;
    }
    let provider_session = params
        .get("agent_session_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| AgentProviderSession {
            launcher: None,
            key: crate::daemon::protocol::AgentProviderSessionKey::SessionId,
            id: id.to_string(),
            transcript_path: None,
        });
    Some(AgentStateReport {
        session_id: session_id.to_string(),
        state: params.get("state")?.as_str()?.to_string(),
        agent: Some(agent),
        provider_session,
        detail: None,
        files: None,
        last_action: None,
        degraded_policy_reason: None,
        model: None,
    })
}

/// A supervisor worker report on the agent-state socket:
/// `{"type":"supervisorReport","sessionId":…,"eventId":…,"body":…}`. The session id is the
/// reporting pane's own (`FERRYX_SESSION_ID`), the same trust an `agentState` line has on this
/// owner-only socket; the hub accepts it only for the open goal bound to that session.
/// On the loopback TCP ingress (Windows) the line also carries this boot's `token`, checked
/// before this parser runs.
/// (`sessionId`, `eventId`, `body`), or `None` for any other line.
pub fn supervisor_report_line(line: &str) -> Option<(String, String, String)> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Wire {
        #[serde(rename = "type")]
        kind: String,
        session_id: String,
        event_id: String,
        body: String,
        #[serde(default, rename = "token")]
        _token: Option<String>,
    }
    let wire: Wire = serde_json::from_str(line.trim()).ok()?;
    (wire.kind == "supervisorReport").then_some((wire.session_id, wire.event_id, wire.body))
}

/// The reply line a herdr client reads, and discards, after each request it sends. Any `pane.*`
/// request is answered, including ones Ferryx does not translate, so the client never waits out
/// its timeout. Lines without a `method` are Ferryx's own reports, which expect no reply.
#[cfg(any(unix, feature = "test-support"))]
pub fn herdr_response_line(line: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    if !value.get("method")?.as_str()?.starts_with("pane.") {
        return None;
    }
    let id = value.get("id").cloned().unwrap_or(serde_json::Value::Null);
    let mut response = serde_json::json!({ "id": id, "result": {} }).to_string();
    response.push('\n');
    Some(response)
}

/// How the ingress must present one report's provider identity to admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngressAdmissionIdentity {
    /// Admit the claim exactly as the report carried it.
    AsReported,
    /// Admit the claim without its pinned path: this family resolves its store from the id alone.
    WithoutPath,
    /// Admit no identity for this report.
    Refused,
}

/// What the ingress did with one report, which decides what the hub may publish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngressOutcome {
    /// The session is not machine-owned, so the local consumer owns its metadata.
    Local,
    /// Admission accepted the identity.
    Admitted,
    /// Admission refused it.
    Refused,
}

/// Agents whose CLI leaves no process-bound record of a fresh session. Measured on claude
/// 2.1.308 (re-explore-5): the transcript is never held open (0/40 lsof samples while working, none
/// at idle) and a fresh launch carries no id in argv. Only a resumed claude names its session
/// (`--resume <uuid>`, read by `ipc::agents::resume_id_from_args`). For these agents the agent's
/// own store file plus the store-recorded cwd stand in for the missing process proof.
/// omp, measured on omarchy 2026-10-23 (`.omo-parity/facts/omp-session-fd-2026-10-23.md`,
/// re-explore-6 §2): it keeps one persistent append handle on its session jsonl only after its first
/// write in that process. A fresh pane before its first turn, or a resumed/reconnected pane while
/// idle, holds no session file open (0/35 /proc fd samples), and `/new` switches the session
/// under an unchanged argv.
/// cline 3.0.73, measured on this Mac (re-explore-7 G1): a fresh pane holds no session file open
/// (0/45 lsof samples on the TUI and hub pids) and carries no `--id` in argv.
/// crush (re-explore-7 G2): every session lives in one shared `.crush/crush.db`, so no open file
/// names one session, and a fresh launch has no `--session` in argv.
pub fn agent_has_no_process_bound_session(agent: &str) -> bool {
    // Which agents leave no process-bound session is their registry entry, not a list here.
    crate::agent_detect::registry::no_process_bound_session(agent)
}

pub fn provider_has_no_process_bound_session(agent: &str, provider: &AgentProviderSession) -> bool {
    // Native mhc opens its JSONL only for each append (maho-core/session_manager.rs),
    // so an idle or fresh session has no persistent transcript handle to discover.
    // That only follows for an agent the launcher can host: a provider whose registry entry
    // does not list `mhc` keeps whatever its own CLI does.
    agent_has_no_process_bound_session(agent)
        || (provider.launcher == Some(crate::daemon::protocol::AgentLauncher::Mhc)
            && crate::agent_detect::registry::launch_binary(agent, "mhc").is_some())
}

/// The discovered id that may bind (and veto) a report. For an agent with no process-bound
/// session, an id read only from the launch argv is dropped: after `/clear`, `/new` or an in-TUI
/// `/resume` the agent writes a new session while its argv still names the old one (measured on
/// claude 2.1.309, re-explore-6 §4). The report is then proven by its own store file instead.
pub fn binding_discovery(
    agent: &str,
    found: String,
    source: ferryx_scope::agent_discovery::DiscoverySource,
) -> Option<String> {
    use crate::agent_detect::registry::{discovery, Discovery};
    use ferryx_scope::agent_discovery::DiscoverySource;
    // A CWD-based store/cache lookup is never process-bound, so it must never veto a report.
    if source == DiscoverySource::CwdFallback {
        return None;
    }
    let launch_only = source == DiscoverySource::LaunchArgv;
    // omo and maho switch conversations in the TUI under an unchanged argv too.
    let argv_goes_stale = agent_has_no_process_bound_session(agent)
        || discovery(agent) == Some(Discovery::EnvironmentThenOpenFiles);
    (!(launch_only && argv_goes_stale)).then_some(found)
}

/// Whether an agent process started after this daemon did. Its launch arguments then name the
/// conversation it was just started with, so a relaunch in the pane is a new conversation. One
/// that outlived an earlier daemon may have switched since. Start times share one unit per OS.
pub fn launched_under_daemon(agent: Option<u64>, daemon: Option<u64>) -> bool {
    matches!((agent, daemon), (Some(agent), Some(daemon)) if agent >= daemon)
}

/// What one attempt to apply a corrected identity achieved.
pub(super) enum Correction {
    Applied,
    /// The retained identity moved under the compare-and-swap; the caller re-reads.
    Stale,
    /// Admission rejected the correction outright.
    Refused,
}

/// What a wire report resolves to once this daemon's own process walk is applied.
pub struct EffectiveReport {
    pub agent: String,
    /// For `omo` and `maho`, `launcher = Mhc` here is this daemon's own finding rather than a
    /// witness carried in from elsewhere: it is set only when a process walk proved `mhc` owns the
    /// pane, and cleared when it could not. No other agent's provider is touched.
    pub provider: Option<AgentProviderSession>,
}

/// Resolve a report's agent against the owner this daemon proved for the pane.
///
/// `mhc` is both the pre-split `omo` launcher and today's `maho` binary, so a pane whose agent
/// still calls itself `omo` is relabelled `maho` when the process walk proves `mhc` owns it - that
/// is the whole point of the split, and it is what makes a reloaded pane stop reporting the old
/// name. The inverse direction clears a launcher this daemon cannot prove, so a replayed or
/// hand-written `maho`+`mhc` report cannot claim omo's store semantics on the strength of the field
/// alone; admission re-derives it from the pane's own process when the pane really is `mhc`-owned.
///
/// When no process walk is available (a machine pane, or a walk that found no agent), an `omo`
/// report carrying the `mhc` launcher is still `maho`'s: that pairing is what the Ferryx extension
/// built into `mhc` sends, and omo's own extension never sends a launcher. The name moves, the
/// unproven launcher is dropped exactly as for an unproven `maho` claim, and a walk that proved a
/// different owner (a genuine `omo` parent) keeps the report's `omo`.
pub fn effective_report(
    reported_agent: &str,
    provider: Option<AgentProviderSession>,
    owner: OwnerProof,
) -> EffectiveReport {
    let agent = reported_agent.trim().to_ascii_lowercase();
    let owns = matches!(owner, OwnerProof::Mhc);
    match agent.as_str() {
        "omo" if owns => EffectiveReport {
            agent: "maho".into(),
            provider: provider.map(with_mhc_launcher),
        },
        "omo"
            if owner == OwnerProof::None
                && provider.as_ref().is_some_and(|provider| {
                    provider.launcher == Some(crate::daemon::protocol::AgentLauncher::Mhc)
                }) =>
        {
            EffectiveReport {
                agent: "maho".into(),
                provider: provider.map(without_launcher),
            }
        }
        "maho" if owns => EffectiveReport {
            agent,
            provider: provider.map(with_mhc_launcher),
        },
        "maho" => EffectiveReport {
            agent,
            provider: provider.map(without_launcher),
        },
        _ => EffectiveReport { agent, provider },
    }
}

pub(super) fn with_mhc_launcher(mut provider: AgentProviderSession) -> AgentProviderSession {
    provider.launcher = Some(crate::daemon::protocol::AgentLauncher::Mhc);
    provider
}

pub(super) fn without_launcher(mut provider: AgentProviderSession) -> AgentProviderSession {
    provider.launcher = None;
    provider
}

/// The provider the ingress hands to admission, given its own verdict.
///
/// Split out from `ingress_identity_for_admission` so the pass-through rule is provable without a
/// daemon: a machine pane has an owner that can still prove a report from its own process walk, so
/// a `Refused` there must not destroy the provider. Every verdict the ingress can already answer
/// keeps its answer, so no other agent's route changes - which is what makes the fix one agent's
/// repair rather than six agents' regression.
pub fn ingress_provider_for_admission(
    provider: &AgentProviderSession,
    decision: Result<IngressAdmissionIdentity, ferryx_foundation::ipc_error::IpcError>,
    machine_owned: bool,
) -> Option<AgentProviderSession> {
    match decision {
        Ok(IngressAdmissionIdentity::WithoutPath) => Some(AgentProviderSession {
            launcher: provider.launcher,
            key: provider.key,
            id: provider.id.clone(),
            transcript_path: None,
        }),
        Ok(IngressAdmissionIdentity::AsReported) => Some(provider.clone()),
        Ok(IngressAdmissionIdentity::Refused) | Err(_) if machine_owned => Some(provider.clone()),
        Ok(IngressAdmissionIdentity::Refused) | Err(_) => None,
    }
}

/// The admission decision for one report's provider claim.
///
/// A claim from a family the machine publishes (`resume_cwd::MACHINE_RESUME_AGENTS`) can lose its
/// pinned path, and only when the id is the one discovery read from the pane's own process AND the
/// claimed path is that agent's own store file for that id on this host. Every family in that list
/// resumes from the id alone (`terminal/shell.rs` `resolve_agent_resume_plan`; omp falls back to the
/// id when no path is given), so a verified path carries nothing the machine needs. A family outside
/// that list keeps its claim exactly as it arrived, so the existing pinned-path rule still decides it.
pub fn ingress_admission_identity(
    agent: &str,
    id: &str,
    has_path: bool,
    discovered: Option<&str>,
    path_is_own_store: bool,
) -> IngressAdmissionIdentity {
    if !has_path || !crate::terminal::resume_cwd::machine_admits_agent(agent) {
        return IngressAdmissionIdentity::AsReported;
    }
    // An agent whose CLI keeps no process-bound record of its session (no open store file, no
    // argv on a fresh launch) can never be discovered; its own store file for the reported id is
    // then the proof, and admit_agent_report still requires that store's cwd to be this pane's.
    // A discovered id that differs is still refused.
    let discovery_unavailable = discovered.is_none() && agent_has_no_process_bound_session(agent);
    if (discovered.is_some_and(|found| found == id.trim()) || discovery_unavailable)
        && path_is_own_store
    {
        return IngressAdmissionIdentity::WithoutPath;
    }
    // The claim names a path this session cannot prove is its own store: admit no identity rather
    // than a path nothing verified.
    IngressAdmissionIdentity::Refused
}

/// Is `claimed` the store file `agent` itself keeps for session `id`?
///
/// The claim must be a regular file inside that agent's own history root (`roots`, from
/// `ipc::agent_history::provider_history_roots`), compared after canonicalization so a symlink
/// cannot pass by spelling, and the agent's own path reader (the one discovery uses) must read
/// exactly `id` from it. crush keeps every session in one shared database, so no file proves one
/// session and its claim is never accepted here; crush reports carry no path anyway.
pub fn ingress_path_is_agent_store(
    agent: &str,
    id: &str,
    claimed: &Path,
    roots: &[(crate::scoped_contracts::CanonicalProvider, PathBuf)],
) -> bool {
    let wire = if agent == "cursor-agent" {
        "cursor"
    } else {
        agent
    };
    let Some(provider) = crate::agent_history::history::provider_from_wire(wire) else {
        return false;
    };
    let Ok(claimed) = std::fs::canonicalize(claimed) else {
        return false;
    };
    if !claimed.is_file() {
        return false;
    }
    let in_own_root = roots
        .iter()
        .filter(|(candidate, _)| *candidate == provider)
        .filter_map(|(_, root)| std::fs::canonicalize(root).ok())
        .any(|root| claimed.starts_with(&root));
    if wire == "antigravity" {
        // Its reported transcript lies outside the store discovery reads open files from.
        return in_own_root
            && uuid::Uuid::parse_str(id.trim()).is_ok()
            && claimed.ends_with(
                Path::new("brain")
                    .join(id.trim())
                    .join(".system_generated/logs/transcript_full.jsonl"),
            );
    }
    in_own_root
        && ferryx_scope::agent_discovery::extract_session_id_from_path(
            wire,
            &claimed.to_string_lossy(),
        )
        .is_some_and(|found| found == id.trim())
}

/// The identity the hub may publish for one report.
pub fn ingress_publish_identity(
    outcome: IngressOutcome,
    reported: Option<AgentProviderSession>,
    admitted: Option<AgentProviderSession>,
) -> Option<AgentProviderSession> {
    match outcome {
        // A local pane keeps the report as reported: its consumer resolves the transcript from it.
        IngressOutcome::Local => reported,
        IngressOutcome::Admitted => admitted,
        // A refused identity is never published, so a stale or foreign claim cannot linger.
        IngressOutcome::Refused => None,
    }
}

pub const MACHINE_IDENTITY_PROBE_FLOOR: Duration = Duration::from_secs(2);

/// Longest wait between probes. kimi and gjc create their session file only after the first
/// persisted message, so a pane can sit at a fresh prompt for a while before discovery can work.
pub const MACHINE_IDENTITY_PROBE_CEILING: Duration = Duration::from_secs(60);

/// Probes per agent process before the observer gives up on it; a new agent process re-arms it.
pub const MACHINE_IDENTITY_PROBE_ATTEMPTS: u32 = 40;

/// Should the foreground observer try process discovery for this pane's agent? Every resumable
/// agent in the registry is probed while the pane does not yet hold a live provider identity
/// (`agent_state::holds_live_provider`). Local panes are included: a daemon started by handover
/// knows no conversation until the agent next reports, and without one an idle pane cannot resume
/// in place or show history.
pub fn machine_identity_probe_wanted(agent: &str, holds_provider: bool) -> bool {
    crate::agent_detect::registry::is_resumable(agent) && !holds_provider
}

/// Wait before probe number `attempts` (0-based), or `None` once the budget is spent. Doubles
/// from the floor up to the ceiling.
pub fn machine_identity_probe_delay(attempts: u32) -> Option<Duration> {
    if attempts >= MACHINE_IDENTITY_PROBE_ATTEMPTS {
        return None;
    }
    let doubled = MACHINE_IDENTITY_PROBE_FLOOR.saturating_mul(1u32 << attempts.min(16));
    Some(doubled.min(MACHINE_IDENTITY_PROBE_CEILING))
}

/// The report a machine owner validates for one ingress report: the resolved identity, plus the
/// files, last action and degraded-policy reason of the agent's own report (`observed`), clamped
/// to their wire bounds. A synthesized report has no `observed` and carries none of them.
pub fn machine_report_hint(
    session_id: &str,
    state: &str,
    agent: Option<String>,
    provider_session: Option<AgentProviderSession>,
    detail: Option<String>,
    observed: Option<&AgentStateReport>,
) -> AgentStateReport {
    let mut hint = AgentStateReport {
        session_id: session_id.to_string(),
        state: state.to_string(),
        agent,
        provider_session,
        detail,
        files: observed.and_then(|report| report.files.clone()),
        last_action: observed.and_then(|report| report.last_action.clone()),
        degraded_policy_reason: observed.and_then(|report| report.degraded_policy_reason.clone()),
        model: None,
    };
    hint.clamp_optional_fields();
    hint
}

/// The report the observer feeds through admission for a discovered provider session. The state
/// word is the retained one, since discovery observes no activity (`idle` when nothing is
/// retained), and the claim carries no path: every `MACHINE_RESUME_AGENTS` member resumes from
/// the id alone, and `admit_agent_report` refuses a pinned path.
pub fn discovered_machine_report(
    session_id: &str,
    agent: &str,
    provider_id: &str,
    retained: Option<&AgentState>,
) -> AgentStateIngressReport {
    discovered_machine_report_with_transcript(session_id, agent, provider_id, None, retained)
}

fn discovered_machine_report_with_transcript(
    session_id: &str,
    agent: &str,
    provider_id: &str,
    transcript_path: Option<String>,
    retained: Option<&AgentState>,
) -> AgentStateIngressReport {
    (
        session_id.to_string(),
        retained.map_or_else(|| "idle".to_string(), |state| state.state.clone()),
        Some(agent.to_string()),
        Some(AgentProviderSession {
            launcher: retained
                .filter(|state| state.agent.as_deref() == Some(agent))
                .and_then(|state| state.provider_session.as_ref())
                .filter(|provider| provider.id == provider_id)
                .and_then(|provider| provider.launcher),
            key: AgentProviderSessionKey::SessionId,
            id: provider_id.to_string(),
            transcript_path,
        }),
        retained.and_then(|state| state.detail.clone()),
    )
}

/// The observer's probe bookkeeping for one pane's current agent process.
pub struct MachineIdentityProbe {
    pub(super) agent_pid: u32,
    pub(super) agent: &'static str,
    /// Provider session retained when this agent process was first seen.
    pub(super) baseline: Option<AgentProviderSession>,
    /// Whether this agent process never held the pane before. One that did (suspended, then
    /// `fg`) may have switched conversations since it started.
    pub first_sight: bool,
    pub(super) attempts: u32,
    pub(super) next_at: tokio::time::Instant,
    pub(super) in_flight: bool,
    pub(super) finished: bool,
}

pub use ferryx_terminal::pty::get_agent_state_rendezvous_path;
#[cfg(any(not(unix), feature = "test-support"))]
pub use ferryx_terminal::pty::AGENT_STATE_RENDEZVOUS_FILE;

/// Publishes the ingress endpoint as one record renamed into place: a reader can never observe
/// this boot's port beside a previous boot's token, or the reverse.
///
/// `fs::rename` replaces an existing destination on every target: Unix `rename(2)`, and Windows
/// `MoveFileExW` with `MOVEFILE_REPLACE_EXISTING` (see `library/std/src/sys/fs/windows.rs`),
/// matching the `std::fs::rename` documentation's "replacing the original file if `to` already
/// exists". A Windows reader does not block the replace: std opens files with a default share
/// mode of `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`.
#[cfg(any(not(unix), feature = "test-support"))]
pub fn publish_agent_state_rendezvous(
    runtime_dir: &Path,
    port: u16,
    token: &str,
) -> std::io::Result<()> {
    let staged = runtime_dir.join(format!("{AGENT_STATE_RENDEZVOUS_FILE}.tmp"));
    fs::write(&staged, format!("{port}\n{token}\n"))?;
    fs::rename(&staged, runtime_dir.join(AGENT_STATE_RENDEZVOUS_FILE))
}

/// Publishes the rendezvous record and only then records the endpoint the accessor reports, so an
/// endpoint is observable exactly when a pane can discover the pair from disk. A publish that
/// fails leaves the endpoint untouched rather than reporting a pair that was never made
/// discoverable.
#[cfg(any(not(unix), feature = "test-support"))]
pub fn publish_agent_state_endpoint(
    endpoint: &Mutex<Option<(u16, String)>>,
    runtime_dir: &Path,
    port: u16,
    token: &str,
) -> std::io::Result<()> {
    publish_agent_state_rendezvous(runtime_dir, port, token)?;
    *endpoint.lock() = Some((port, token.to_owned()));
    Ok(())
}

/// Drops a previous boot's rendezvous record, including the two-file pair older builds published.
/// A listener that fails to bind or publish must not leave a stale pair looking valid.
#[cfg(any(not(unix), feature = "test-support"))]
pub fn clear_stale_agent_state_rendezvous(runtime_dir: &Path) {
    let staged = format!("{AGENT_STATE_RENDEZVOUS_FILE}.tmp");
    for name in [
        AGENT_STATE_RENDEZVOUS_FILE,
        staged.as_str(),
        "agent-state.port",
        "agent-state.token",
    ] {
        match fs::remove_file(runtime_dir.join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                %error,
                file = name,
                "Failed to remove stale agent state rendezvous"
            ),
        }
    }
}

impl DaemonServer {
    /// The loopback TCP endpoint (`port`, bearer `token`) the agent-state ingress bound, or
    /// `None` while it has not bound. Unix exposes the socket path through
    /// [`agent_state_socket_path`] instead.
    pub fn agent_state_endpoint(&self) -> Option<(u16, String)> {
        self.agent_state_endpoint.lock().clone()
    }

    /// Bearer token every connection must present before a request is dispatched on
    /// loopback transports (Windows). Returns None on Unix where filesystem permissions
    /// enforce ownership.
    #[cfg(feature = "test-support")]
    pub fn transport_token(&self) -> Option<&str> {
        #[cfg(not(unix))]
        {
            Some(&self.transport_token)
        }
        #[cfg(unix)]
        {
            None
        }
    }

    /// True once this boot's agent-state ingress was observed to fail, so an absent endpoint is
    /// reported as a failure instead of being inferred from a `None` that also means "not yet".
    pub fn agent_state_ingress_unavailable(&self) -> bool {
        self.agent_state_ingress_unavailable
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Observes the agent-state ingress outcome, records it, and only then releases the readiness
    /// signal. That order is the contract: a client released by the signal can spawn a pane
    /// immediately, and the pane reads its agent-state endpoint as it spawns, so recording the
    /// outcome afterwards would announce a boot whose panes already lost the ingress.
    ///
    /// A missing ingress is recorded and warned about, never fatal. Terminals are the product and
    /// must keep working; agent-state reporting is only an observability ingress, so the
    /// degradation has to be visible and reportable rather than turned into a refused boot.
    pub fn settle_agent_state_ingress<S: FnOnce()>(
        &self,
        ingress: Option<tokio::task::JoinHandle<()>>,
        signal_ready: S,
    ) {
        // The handle is deliberately dropped rather than awaited: the ingress task, when there is
        // one, serves this boot for as long as it runs.
        if ingress.is_none() {
            self.agent_state_ingress_unavailable
                .store(true, std::sync::atomic::Ordering::Release);
            tracing::warn!(
                "Agent-state ingress unavailable for this boot: no agent-state endpoint was \
                 bound or published, so panes will not receive one and agent-state reporting is \
                 unavailable for their lifetime; terminals are unaffected"
            );
        }
        signal_ready();
    }

    /// Parses one newline-delimited extension report, rejecting states the UI cannot render. The
    /// whole line travels along so its files, last action and guard decision are not dropped.
    pub fn parse_agent_state_line(
        line: &str,
    ) -> Option<(AgentStateIngressReport, AgentStateReportLine)> {
        let line = serde_json::from_str::<AgentStateReportLine>(line.trim()).ok()?;
        // A pinned lane model is read back from the agent's own SessionStart report.
        let reported_model = line
            .report
            .model
            .clone()
            .filter(|_| matches!(line.report.agent.as_deref(), Some("claude" | "codex")))
            .map(|model| (line.report.session_id.clone(), model));
        let admitted = Self::admit_agent_state_report(line.report.clone())?;
        if let Some((session_id, model)) = reported_model {
            crate::agent_control::model_readback::note(&session_id, &model);
        }
        Some((admitted, line))
    }

    #[cfg(feature = "test-support")]
    pub fn parse_agent_state_report(line: &str) -> Option<AgentStateIngressReport> {
        Self::parse_agent_state_line(line).map(|(report, _)| report)
    }

    /// Parses one herdr `pane.report_agent` line from a known herdr-reporting agent.
    #[cfg(any(unix, feature = "test-support"))]
    pub fn parse_herdr_report(line: &str) -> Option<AgentStateIngressReport> {
        translate_herdr_report(line).and_then(Self::admit_agent_state_report)
    }

    /// Rejects states the UI cannot render and drops a provider session the agent cannot resume.
    pub fn admit_agent_state_report(report: AgentStateReport) -> Option<AgentStateIngressReport> {
        ferryx_core::protocol_kernels::AgentStateWord::admit(&report.state)?;
        let provider_session = report.provider_session.filter(|provider| {
            report.agent.as_deref().is_some_and(|agent| {
                crate::terminal::shell::resolve_agent_resume_plan(agent, provider).is_ok()
            })
        });
        Some((
            report.session_id,
            report.state,
            report.agent,
            provider_session,
            report.detail,
        ))
    }

    /// The pid of a pane's own PTY, when it has a live one.
    pub(super) fn ingress_pty_pid(&self, session_id: &str) -> Option<u32> {
        self.session_service
            .machine_pty(session_id)
            .and_then(|pty| pty.pid())
    }

    /// Is `claimed` the record `provider_id` has in the stores `agent` may be read from?
    ///
    /// Both sides are canonicalized and the claim must be a regular file, so a symlink or a
    /// directory cannot pass by spelling alone. The roots come from the same table
    /// `resolve_agent_resume_cwd` searches (`registry::store_markers`), so ingress and
    /// resume can never disagree about where a session may live. Only the per-agent session
    /// directories count: the legacy flat `~/.omo/sessions` root is a search root the builder
    /// knows, but no `transcript_path_for_session` layout produces a path under it, so a claim
    /// there stays refused exactly as the pre-split daemon refused it.
    pub(super) fn ingress_path_is_own_store(provider_id: &str, claimed: &str, agent: &str) -> bool {
        let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
        else {
            return false;
        };
        Self::ingress_path_is_own_store_in(Path::new(&home), provider_id, claimed, agent)
    }

    /// `ingress_path_is_own_store` against an explicit home: the injection seam for tests, so they
    /// never have to move the process-wide `HOME` out from under a concurrent test.
    pub fn ingress_path_is_own_store_in(
        home: &Path,
        provider_id: &str,
        claimed: &str,
        agent: &str,
    ) -> bool {
        let Ok(claimed_path) = std::fs::canonicalize(Path::new(claimed)) else {
            return false;
        };
        if !claimed_path.is_file() {
            return false;
        }
        crate::agent_detect::registry::store_markers(agent)
            .unwrap_or_default()
            .iter()
            .filter(|marker| marker.ends_with("agent/sessions/"))
            .filter_map(|marker| {
                crate::agent_transcript::transcript_path_in(
                    &home.join(marker.trim_matches('/')),
                    provider_id,
                )
            })
            .any(|expected| std::fs::canonicalize(&expected).is_ok_and(|path| path == claimed_path))
    }

    /// The identity admission must see for one report, or `None` when none may be admitted.
    ///
    /// Every process-table and filesystem read happens inside `run_blocking`: discovery walks the
    /// process table and reads a process environment, and the path check touches the filesystem, so
    /// neither may run on the reactor.
    pub(super) async fn ingress_identity_for_admission(
        self: &Arc<Self>,
        session_id: &str,
        agent: Option<&str>,
        reported: Option<&AgentProviderSession>,
        machine_owned: bool,
    ) -> Option<AgentProviderSession> {
        let provider = reported?;
        let Some(agent) = agent else {
            return Some(provider.clone());
        };
        if provider.transcript_path.is_none()
            || !crate::terminal::resume_cwd::machine_admits_agent(agent)
        {
            return Some(provider.clone());
        }
        let server = Arc::clone(self);
        let session_id = session_id.to_string();
        let agent = agent.to_string();
        let id = provider.id.clone();
        let claimed = provider.transcript_path.clone().unwrap_or_default();
        let store_proof_only = provider_has_no_process_bound_session(&agent, provider);
        let decision = ferryx_foundation::blocking::run_blocking(move || {
            let discovered = server
                .ingress_pty_pid(&session_id)
                .filter(|_| crate::terminal::resume_cwd::discovery_names_the_pane(&agent))
                .and_then(|pid| ferryx_scope::agent_discovery::discover_agent_session(pid, &agent))
                .and_then(|(found, source)| binding_discovery(&agent, found, source));
            // With no discovered id, an agent that keeps no process-bound session record is
            // checked against the id it reported; every other agent proves nothing without one.
            let store_id = discovered
                .clone()
                .or_else(|| store_proof_only.then(|| id.trim().to_string()));
            let path_is_own_store = store_id.as_deref().is_some_and(|found| {
                if uses_omo_store(&agent) {
                    Self::ingress_path_is_own_store(found, &claimed, &agent)
                } else {
                    ferryx_foundation::runtime_paths::home_dir().is_some_and(|home| {
                        ingress_path_is_agent_store(
                            &agent,
                            found,
                            Path::new(&claimed),
                            &ferryx_remote_gateway::remote_ipc::agent_history::provider_history_roots(&home),
                        )
                    })
                }
            });
            if discovered.is_none() && store_proof_only && path_is_own_store {
                return Ok(IngressAdmissionIdentity::WithoutPath);
            }
            Ok(ingress_admission_identity(
                &agent,
                &id,
                true,
                discovered.as_deref(),
                path_is_own_store,
            ))
        })
        .await;
        ingress_provider_for_admission(provider, decision, machine_owned)
    }

    /// Corrects a retained identity that the pane's own process contradicts, once per reload.
    ///
    /// Nothing re-reports when a pane is reloaded: attach replays the retained state and discovery
    /// deliberately leaves an agent-reported provider alone. So a pane that reported `omo` before
    /// the binary split keeps that name forever, even after its process became `mhc`. This walks the
    /// process table, rebuilds the identity the pane must carry, and applies it through the hub's
    /// compare-and-swap so a report that landed during the walk is never overwritten.
    ///
    /// Returns whether the retained identity changed. Never invents an identity: with no proof, or a
    /// pane whose agent is not the `omo`/`maho` pair this split renamed, it changes nothing.
    pub async fn reconcile_retained_identity(self: &Arc<Self>, session_id: &str) -> bool {
        // A compare-and-swap failure means the retained identity moved between the read and the
        // write, so the next attempt recomputes against the value that replaced it. Three attempts
        // cover every mover (protocol publication, discovery, removal); a source that genuinely
        // flaps is bounded to one attempt per call rather than being allowed to spin here.
        for _ in 0..3 {
            let Some(previous) = self.agent_states.retained_state(session_id) else {
                return false;
            };
            let Some(reported_agent) = previous.agent.clone() else {
                return false;
            };
            if reported_agent != "omo" && reported_agent != "maho" {
                return false;
            }
            let Some(pid) = self.ingress_pty_pid(session_id) else {
                return false;
            };
            let owner = match ferryx_foundation::blocking::run_blocking(move || {
                Ok(ferryx_scope::agent_discovery::prove_pane_owner(pid))
            })
            .await
            {
                Ok(owner) => owner,
                Err(_) => return false,
            };
            // The walk reads a live process table, so the pane may have been replaced while it ran;
            // a proof taken against a dead pid says nothing about the pane that exists now.
            if self.ingress_pty_pid(session_id) != Some(pid) {
                return false;
            }
            let local = effective_report(&reported_agent, previous.provider_session.clone(), owner);
            let unchanged =
                local.agent == reported_agent && local.provider == previous.provider_session;
            if unchanged {
                return false;
            }
            match self
                .admit_corrected_identity(session_id, &previous, local)
                .await
            {
                Correction::Applied => return true,
                Correction::Stale => continue,
                Correction::Refused => return false,
            }
        }
        false
    }

    /// Feeds one corrected identity back through admission and applies the owner's answer.
    ///
    /// A machine pane must be re-admitted rather than published to directly, because its owner
    /// wrote the session and only it can rewrite the identity on its own side. The replacement value
    /// is built from what that call resolved, never from the walk that proposed it - a second walk
    /// may legitimately have cleared the launcher the first one proved.
    pub(super) async fn admit_corrected_identity(
        self: &Arc<Self>,
        session_id: &str,
        previous: &AgentState,
        local: EffectiveReport,
    ) -> Correction {
        let expected_agent = previous.agent.clone();
        let report = (
            session_id.to_string(),
            previous.state.clone(),
            Some(local.agent.clone()),
            local.provider.clone(),
            previous.detail.clone(),
        );
        let launch_argv = self.agent_states.launch_argv_session(session_id).is_some();
        let sessions = &self.session_service;
        let Some((outcome, resolved)) = self
            .resolve_agent_state_report(sessions, report, previous.origin, None, launch_argv)
            .await
        else {
            return Correction::Refused;
        };
        let correction = match outcome {
            // A machine pane: its owner wrote the session, so only its answer may be published.
            IngressOutcome::Admitted => IdentityCorrection {
                expected_agent,
                expected_provider: previous.provider_session.clone(),
                agent: resolved.agent.unwrap_or_default(),
                provider: resolved.provider_session,
            },
            // The pane is local after all, and this daemon's own walk is the whole authority here:
            // admission found no owner to ask, so its output is only a re-run of the same rules.
            IngressOutcome::Local => IdentityCorrection {
                expected_agent,
                expected_provider: previous.provider_session.clone(),
                agent: local.agent,
                provider: local.provider,
            },
            IngressOutcome::Refused => return Correction::Refused,
        };
        if correction.agent.is_empty() {
            return Correction::Refused;
        }
        if self.agent_states.correct_identity(session_id, correction) {
            Correction::Applied
        } else {
            Correction::Stale
        }
    }

    /// Fold one parsed ingress report into the hub.
    ///
    /// A report is admitted as a machine session only when this daemon owns the session. A local
    /// pane keeps the metadata it reported, and a refused identity never replaces a published one.
    /// `line` is the agent's whole report (absent for a herdr report, which carries nothing
    /// more); once the session resolves, its edited files are stamped into the companion state
    /// off this connection's task and its guard decision is logged.
    pub async fn ingest_agent_state_report(
        self: &Arc<Self>,
        states: &Arc<AgentStateHub>,
        sessions: &Arc<DaemonSessionService>,
        report: AgentStateIngressReport,
        line: Option<AgentStateReportLine>,
    ) {
        if let Some((_, state)) = self
            .resolve_agent_state_report(
                sessions,
                report,
                crate::daemon::protocol::AgentStateOrigin::Agent,
                line.as_ref().map(|line| &line.report),
                false,
            )
            .await
        {
            // The action the agent named for itself, bounded like every other report field.
            let last_action = line
                .as_ref()
                .and_then(|line| {
                    crate::daemon::session_service::AgentReportObservation::from_report(
                        &line.report,
                    )
                })
                .and_then(|observation| observation.last_action);
            let session_id = state.session_id.clone();
            let previous_state = states.current(&session_id).map(|current| current.state);
            let new_state = state.state.clone();
            let turn_agent = state.agent.clone();
            let turn_started_flag = line.as_ref().is_some_and(|line| line.turn_started);
            // Stored first: the publish makes the observer read the pane's dialog again.
            if let Some(pending) = line.as_ref().and_then(|line| line.permissions.clone()) {
                self.remote_state
                    .agent_events
                    .set_permissions(&session_id, pending);
            }
            states.publish_canonical_with_action(state, last_action);
            if let Some(current) = states.current(&session_id) {
                self.remote_state.agent_events.set_provider_session_id(
                    &session_id,
                    current.provider_session.as_ref().map(|s| s.id.as_str()),
                );
            }
            if crate::daemon::turn_checkpoint::should_capture_turn_checkpoint(
                previous_state.as_deref(),
                &new_state,
                turn_started_flag,
            ) {
                let target = sessions
                    .session_metadata
                    .read()
                    .get(&session_id)
                    .map(|meta| {
                        (
                            meta.cwd.clone(),
                            meta.workspace_id.clone(),
                            meta.worktree.is_some(),
                        )
                    });
                if let Some((cwd, workspace_id, has_managed_worktree)) = target {
                    let now_ms = crate::agent_accounts::now_ms();
                    drop(ferryx_foundation::task::spawn(async move {
                        if let Err(error) =
                            crate::daemon::turn_checkpoint::maybe_capture_managed_turn_checkpoint(
                                cwd,
                                workspace_id,
                                has_managed_worktree,
                                turn_agent,
                                None,
                                now_ms,
                            )
                            .await
                        {
                            tracing::debug!(
                                %error,
                                "Could not capture automatic turn worktree checkpoint"
                            );
                        }
                    }));
                }
            }
            if let Some(line) = line {
                if line.turn_failed {
                    let observers = &self.remote_state.agent_observers;
                    observers.turn_failed(&line.report.session_id);
                }
                let store_path =
                    crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))
                        .map(|data_dir| crate::attribution::companion_state_path(&data_dir));
                drop(ferryx_foundation::task::spawn(async move {
                    if let Err(error) =
                        DaemonSessionService::record_agent_report_line(line, store_path).await
                    {
                        tracing::warn!(%error, "Could not record the agent's file edits");
                    }
                }));
            }
        }
    }

    /// Runs one report through ingress identity, machine-owner validation and
    /// `admit_agent_report`, and returns the outcome with the state the hub may publish. `None`
    /// means nothing may be published (the session exited, expired, or its owner is unreachable).
    /// `observed` is the agent's own report, whose files, last action and degraded-policy reason
    /// go to the machine owner with the identity. `launch_argv` marks a provider session read only
    /// from the agent's launch arguments, which the machine owner does not record.
    pub async fn resolve_agent_state_report(
        self: &Arc<Self>,
        sessions: &Arc<DaemonSessionService>,
        report: AgentStateIngressReport,
        origin: crate::daemon::protocol::AgentStateOrigin,
        observed: Option<&AgentStateReport>,
        launch_argv: bool,
    ) -> Option<(IngressOutcome, AgentState)> {
        let (session_id, state, agent, reported, detail) = report;
        // Ownership is decided before the ingress runs: the ingress must know whether this pane is
        // machine-owned to choose its answer, and it cannot ask without recursing into this call.
        // Only the journal answers it: `machine_detail_routed` also describes desktop panes, whose
        // owner is proven by the walk below.
        let machine = match sessions.machine_journal_detail_routed(&session_id).await {
            Ok(crate::remote::machine_protocol::SessionDetail::Running { session }) => {
                Some(session)
            }
            // An exited or expired session, or an unreachable owner, publishes nothing.
            Ok(_) => return None,
            Err(error) if error == "SESSION_NOT_FOUND" => None,
            Err(error) => {
                tracing::debug!(%error, "Machine agent owner unavailable");
                return None;
            }
        };
        // The pane's own process decides which program it runs. This runs before admission because
        // admission's store rules read the resolved name, and after the machine check because a
        // machine pane has no local PTY to walk.
        let owner = match (machine.is_none(), self.ingress_pty_pid(&session_id)) {
            (true, Some(pid)) => ferryx_foundation::blocking::run_blocking(move || {
                Ok(ferryx_scope::agent_discovery::prove_pane_owner(pid))
            })
            .await
            .unwrap_or(OwnerProof::None),
            _ => OwnerProof::None,
        };
        let resolved = agent
            .as_deref()
            .map(|reported_agent| effective_report(reported_agent, reported.clone(), owner));
        let (agent, reported) = match resolved {
            Some(resolved) => (Some(resolved.agent), resolved.provider),
            // No agent reported: nothing to resolve, and an empty name must never be published.
            None => (None, reported),
        };
        let admitted = self
            .ingress_identity_for_admission(
                &session_id,
                agent.as_deref(),
                reported.as_ref(),
                machine.is_some(),
            )
            .await;
        let (outcome, admitted_provider) = match machine {
            Some(session) => {
                let hint = machine_report_hint(
                    &session_id,
                    &state,
                    agent.clone(),
                    admitted.clone(),
                    detail.clone(),
                    observed,
                );
                match sessions
                    .validate_machine_agent_report(session.target, hint, launch_argv)
                    .await
                {
                    // Publish the owner-admitted provider session rather than the pre-admission
                    // claim: `admit_agent_report` proves `mhc` ownership from the pane's PTY,
                    // restores `launcher: Some(Mhc)`, and strips the transcript path.
                    Ok(committed) => (
                        IngressOutcome::Admitted,
                        committed.provider_session.or(admitted),
                    ),
                    // Not machine-owned: this pane's local consumer owns its metadata.
                    Err(error) if error == "SESSION_NOT_FOUND" => (IngressOutcome::Local, admitted),
                    // A local PTY running an agent outside `MACHINE_RESUME_AGENTS` (e.g. `pi`)
                    // is not a spoofing refusal: the machine journal declines to publish it for
                    // remote spawns, while this daemon still preserves the conversation locally.
                    Err(error)
                        if error == "AGENT_RESUME_UNSUPPORTED"
                            && self.ingress_pty_pid(&session_id).is_some() =>
                    {
                        (IngressOutcome::Local, admitted)
                    }
                    Err(error) => {
                        tracing::debug!(%error, "Machine agent metadata rejected");
                        (IngressOutcome::Refused, None)
                    }
                }
            }
            None => (IngressOutcome::Local, admitted),
        };
        Some((
            outcome,
            AgentState {
                session_id,
                state,
                agent,
                provider_session: ingress_publish_identity(outcome, reported, admitted_provider),
                detail,
                origin,
                outcome: None,
                kind: None,
            },
        ))
    }

    /// Re-explore-4 G2: gives a machine-owned pane the provider session its agent holds when the
    /// agent reports nothing itself (kimi, copilot and gjc have no reporter; any other
    /// `MACHINE_RESUME_AGENTS` member whose reporter is absent is covered the same way).
    ///
    /// `pty_pid` is the pane's own PTY process, the root `admit_agent_report` re-runs discovery
    /// from, so both reads agree on which process they mean. The synthesized report goes through
    /// the same `resolve_agent_state_report` path as an agent's own report, so machine-owner
    /// validation and `admit_agent_report` (discovered id, resume plan, store cwd) still decide
    /// it. `baseline` is the provider session retained when this agent process was first seen, and
    /// `first_sight` whether that was the first time it held the pane.
    ///
    /// Returns true when probing this agent process can stop: the id was admitted and published,
    /// or an identity is already present that discovery must not replace.
    pub(super) async fn admit_discovered_machine_agent(
        self: &Arc<Self>,
        session_id: &str,
        agent: &'static str,
        agent_pid: u32,
        pty_pid: u32,
        baseline: Option<AgentProviderSession>,
        first_sight: bool,
    ) -> bool {
        let discovered = ferryx_foundation::blocking::run_blocking(move || {
            use crate::daemon::owner_admission::process_start_time;
            let found = ferryx_scope::agent_discovery::discover_agent_session(pty_pid, agent);
            Ok(found.map(|(id, source)| {
                let launched_here = first_sight
                    && launched_under_daemon(
                        process_start_time(agent_pid),
                        process_start_time(std::process::id()),
                    );
                let transcript_path = if agent == "pi" {
                    ferryx_scope::agent_discovery::pi_transcript_path_for_id(&id)
                } else {
                    None
                };
                (id, source, launched_here, transcript_path)
            }))
        })
        .await
        .ok()
        .flatten();
        let Some((id, source, launched_here, transcript_path)) = discovered else {
            return false;
        };
        // A CWD-based store/cache lookup is not process-bound and can point to another session in
        // the same directory, so never bind it to this pane; keep probing until a live handle or
        // hook report names the real conversation.
        if source == ferryx_scope::agent_discovery::DiscoverySource::CwdFallback {
            return false;
        }
        // Still the best guess for a pane nothing else names, but it must not replace the
        // conversation a client already stored.
        let launch_argv = !launched_here && binding_discovery(agent, id.clone(), source).is_none();
        let retained = self.agent_states.retained_state(session_id);
        let current = self.agent_states.current(session_id);
        let already_published = retained
            .as_ref()
            .and_then(|state| state.provider_session.as_ref())
            .is_some_and(|provider| provider.id == id);
        // An id marked as read from an older launch is news once a live handle or new launch names
        // it.
        let confirms = !launch_argv
            && current
                .as_ref()
                .is_some_and(|state| state.provider_session.is_none());
        let holds_live = crate::daemon::agent_state::holds_live_provider(
            if launch_argv {
                retained.as_ref()
            } else {
                current.as_ref()
            },
            baseline.as_ref(),
        );
        if (already_published && !confirms) || holds_live {
            return true;
        }
        let report = discovered_machine_report_with_transcript(
            session_id,
            agent,
            &id,
            transcript_path,
            retained.as_ref(),
        );
        let sessions = self.session_service.clone();
        let resolved = self
            .resolve_agent_state_report(
                &sessions,
                report,
                crate::daemon::protocol::AgentStateOrigin::ProcessDiscovered,
                None,
                launch_argv,
            )
            .await;
        match resolved {
            // A refused identity is never published. A local pane has no machine owner to ask: the
            // id was read from the pane's own agent process, which is the proof.
            Some((IngressOutcome::Admitted | IngressOutcome::Local, state))
                if state.provider_session.is_some() =>
            {
                // The machine owner answers with the conversation it already knows, if any.
                let names_argv = state
                    .provider_session
                    .as_ref()
                    .is_some_and(|provider| provider.id == id);
                if launch_argv && names_argv {
                    self.agent_states
                        .publish_launch_argv(state, baseline.as_ref());
                } else {
                    self.agent_states
                        .publish_discovered(state, baseline.as_ref());
                }
                true
            }
            Some((outcome, _)) => {
                tracing::debug!(
                    session_id,
                    agent,
                    ?outcome,
                    "discovered machine identity not admitted"
                );
                false
            }
            None => false,
        }
    }

    /// One observer tick's G2 bookkeeping for a pane whose foreground is `agent` (process
    /// `agent_pid`): starts a probe when one is due, rate-limited by
    /// `machine_identity_probe_delay` and bounded by `MACHINE_IDENTITY_PROBE_ATTEMPTS`. A new
    /// agent process in the pane re-arms the budget. The probe itself, including the
    /// machine-ownership read, runs off the tick and reports back through `done`. `seen` keeps
    /// the agent processes each pane has held: a pid used again in the same pane only leaves the
    /// new agent's launch arguments a hint until it reports.
    pub fn schedule_machine_identity_probe(
        self: &Arc<Self>,
        probes: &mut HashMap<String, MachineIdentityProbe>,
        seen: &mut HashMap<String, std::collections::HashSet<u32>>,
        done: &tokio::sync::mpsc::UnboundedSender<(String, u32, bool)>,
        session_id: &str,
        agent_pid: u32,
        agent: &'static str,
    ) {
        if !crate::agent_detect::registry::is_resumable(agent) {
            probes.remove(session_id);
            return;
        }
        let now = tokio::time::Instant::now();
        let same_process = probes
            .get(session_id)
            .is_some_and(|probe| probe.agent_pid == agent_pid && probe.agent == agent);
        if !same_process {
            let baseline = self
                .agent_states
                .retained_state(session_id)
                .and_then(|state| state.provider_session);
            let first_sight = seen
                .entry(session_id.to_string())
                .or_default()
                .insert(agent_pid);
            probes.insert(
                session_id.to_string(),
                MachineIdentityProbe {
                    agent_pid,
                    agent,
                    baseline,
                    first_sight,
                    attempts: 0,
                    next_at: now,
                    in_flight: false,
                    finished: false,
                },
            );
        }
        let Some(probe) = probes.get_mut(session_id) else {
            return;
        };
        if probe.finished || probe.in_flight || now < probe.next_at {
            return;
        }
        if crate::daemon::agent_state::holds_live_provider(
            self.agent_states.current(session_id).as_ref(),
            probe.baseline.as_ref(),
        ) {
            // A held identity is normally left alone, but a pane whose retained label contradicts
            // its own process is exactly the case this probe exists for: without a correction here
            // an idle `mhc` pane keeps the name it reported before the reload and never converges.
            // The correction is owner-proven and compare-and-swapped, so it cannot overwrite a
            // newer report. This tick runs on the reactor thread that dispatches it, so the walk
            // goes out as its own task - and only for the pair the split renamed, since no other
            // agent has an owner-derived identity to converge to.
            let retained_is_pair = self
                .agent_states
                .current(session_id)
                .is_some_and(|state| matches!(state.agent.as_deref(), Some("omo" | "maho")));
            if retained_is_pair {
                let server = Arc::clone(self);
                let reconcile_session = session_id.to_string();
                ferryx_foundation::task::spawn(async move {
                    server.reconcile_retained_identity(&reconcile_session).await;
                });
            }
            probe.finished = true;
            return;
        }
        let Some(delay) = machine_identity_probe_delay(probe.attempts) else {
            probe.finished = true;
            return;
        };
        let Some(pty_pid) = self
            .terminal_service
            .get_session(session_id)
            .and_then(|session| session.pid())
        else {
            probe.finished = true;
            return;
        };
        probe.attempts += 1;
        probe.next_at = now + delay;
        probe.in_flight = true;
        let baseline = probe.baseline.clone();
        let first_sight = probe.first_sight;
        let server = Arc::clone(self);
        let done = done.clone();
        let session_id = session_id.to_string();
        ferryx_foundation::task::spawn(async move {
            let holds = crate::daemon::agent_state::holds_live_provider(
                server.agent_states.current(&session_id).as_ref(),
                baseline.as_ref(),
            );
            let finished = if machine_identity_probe_wanted(agent, holds) {
                server
                    .admit_discovered_machine_agent(
                        &session_id,
                        agent,
                        agent_pid,
                        pty_pid,
                        baseline,
                        first_sight,
                    )
                    .await
            } else {
                // An identity already present stays.
                true
            };
            let _ = done.send((session_id, agent_pid, finished));
        });
    }

    #[cfg(unix)]
    pub fn spawn_agent_state_listener(self: &Arc<Self>) -> Option<tokio::task::JoinHandle<()>> {
        use crate::daemon::handover::AuthorityListenerRole;
        let path = get_agent_state_socket_path();
        // A committed HandoverCandidate keeps serving the agent-state listener it inherited
        // (todo 8): the path panes already hold never disappears.
        let inherited = self
            .handover_manager
            .take_inherited_listener(AuthorityListenerRole::AgentState)
            .and_then(|listener| match UnixListener::from_std(listener) {
                Ok(listener) => Some(listener),
                Err(error) => {
                    tracing::warn!(%error, "Failed to serve the inherited agent state listener");
                    None
                }
            });
        let listener = match inherited {
            Some(listener) => listener,
            None => {
                let _ = fs::remove_file(&path);
                let listener = match UnixListener::bind(&path) {
                    Ok(listener) => listener,
                    Err(error) => {
                        tracing::warn!(%error, "Failed to bind agent state socket");
                        return None;
                    }
                };
                if let Err(error) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
                    tracing::warn!(%error, "Failed to secure agent state socket");
                }
                listener
            }
        };
        {
            use std::os::fd::AsRawFd;
            if let Err(error) = self.handover_manager.register_authority_listener(
                AuthorityListenerRole::AgentState,
                listener.as_raw_fd(),
            ) {
                tracing::warn!(%error, "Agent state listener cannot be handed to a successor");
            }
        }

        let server = Arc::clone(self);
        let states = Arc::clone(&self.agent_states);
        let sessions = self.session_service.clone();
        let manager = Arc::clone(&self.handover_manager);
        Some(ferryx_foundation::task::spawn(async move {
            let mut clients = tokio::task::JoinSet::new();
            loop {
                // None: the listener belongs to the successor now; close this copy.
                let Some(accepted) = manager.gated_accept(|| listener.accept()).await else {
                    drop(listener);
                    break;
                };
                let Ok((stream, _)) = accepted else {
                    continue;
                };
                manager.note_accept(AuthorityListenerRole::AgentState);
                let states = Arc::clone(&states);
                let sessions = sessions.clone();
                let server = Arc::clone(&server);
                while clients.try_join_next().is_some() {}
                clients.spawn(ferryx_foundation::task::boxed(
                    server.serve_agent_state_connection(states, sessions, stream),
                ));
            }
        }))
    }

    /// Serves one connection on the unix agent-state socket: Ferryx's own `agentState` reports,
    /// and herdr `pane.*` requests from agents that report through `HERDR_SOCKET_PATH`.
    ///
    /// herdr lines carry no token. They are accepted only here, where the 0600 socket is the
    /// ownership boundary, and never on the loopback TCP ingress, which needs this boot's token.
    #[cfg(unix)]
    pub async fn serve_agent_state_connection(
        self: Arc<Self>,
        states: Arc<AgentStateHub>,
        sessions: Arc<DaemonSessionService>,
        stream: tokio::net::UnixStream,
    ) {
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            if let Some(report) = supervisor_report_line(&line) {
                // A worker's ordinary report for its own supervisor goal: one JSON reply line.
                let outcome = crate::hub_runtime::supervisor_worker_report(report).await;
                let mut reply = outcome.to_string();
                reply.push('\n');
                if let Err(error) = write_half.write_all(reply.as_bytes()).await {
                    tracing::debug!(%error, "supervisor report client left before its reply");
                }
                // A stored report is a new transcript row: every Supervisor view reads again.
                crate::hub_runtime::announce_worker_report(&self.remote_state, &outcome);
            } else if let Some(response) = herdr_response_line(&line) {
                // Answer before ingesting: the herdr client gives up after 500 ms, and admission
                // may wait on a blocking journal read.
                if let Err(error) = write_half.write_all(response.as_bytes()).await {
                    tracing::debug!(%error, "herdr client left before its reply");
                }
                if let Some(report) = Self::parse_herdr_report(&line) {
                    self.ingest_agent_state_report(&states, &sessions, report, None)
                        .await;
                }
            } else if let Some((report, line)) = Self::parse_agent_state_line(&line) {
                self.ingest_agent_state_report(&states, &sessions, report, Some(line))
                    .await;
            }
            line.clear();
        }
    }

    /// Windows/Linux counterpart of the unix socket ingress: a loopback TCP listener the bundled
    /// extension reaches through `FERRYX_AGENT_STATE_PORT`/`FERRYX_AGENT_STATE_TOKEN`, the same
    /// TCP mode remote sessions already use. Any local process can connect to a loopback port,
    /// so a report is accepted only when it carries this boot's token.
    #[cfg(not(unix))]
    pub fn spawn_agent_state_listener(self: &Arc<Self>) -> Option<tokio::task::JoinHandle<()>> {
        // The previous boot's record is dropped before this boot publishes: a listener that fails
        // to bind below must not leave the old boot's endpoint looking valid. The reported
        // endpoint is dropped with it, so no failure path below can leave this boot reporting an
        // endpoint while nothing is discoverable on disk.
        clear_stale_agent_state_rendezvous(&get_runtime_dir());
        *self.agent_state_endpoint.lock() = None;
        let bound = match std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)) {
            Ok(bound) => bound,
            Err(error) => {
                tracing::warn!(%error, "Failed to bind agent state listener");
                return None;
            }
        };
        if let Err(error) = bound.set_nonblocking(true) {
            tracing::warn!(%error, "Failed to configure agent state listener");
            return None;
        }
        let port = match bound.local_addr() {
            Ok(address) => address.port(),
            Err(error) => {
                tracing::warn!(%error, "Failed to read agent state listener address");
                return None;
            }
        };
        let listener = match TcpListener::from_std(bound) {
            Ok(listener) => listener,
            Err(error) => {
                tracing::warn!(%error, "Failed to register agent state listener");
                return None;
            }
        };
        let token = generate_transport_token();
        // A pane reads the endpoint out of this record as it spawns, so it must be on disk before
        // the accept loop admits a connection. Port and token travel as one renamed file, so a
        // reader can never observe one half of a pair, and the endpoint is recorded only once that
        // file exists.
        if let Err(error) = publish_agent_state_endpoint(
            &self.agent_state_endpoint,
            &get_runtime_dir(),
            port,
            &token,
        ) {
            tracing::warn!(%error, "Failed to publish agent state rendezvous");
            return None;
        }
        tracing::info!(port, "Agent state ingress listening on loopback");

        let server = Arc::clone(self);
        let states = Arc::clone(&self.agent_states);
        let sessions = self.session_service.clone();
        Some(ferryx_foundation::task::spawn(async move {
            let mut clients = tokio::task::JoinSet::new();
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                let states = Arc::clone(&states);
                let sessions = sessions.clone();
                let token = token.clone();
                let server = Arc::clone(&server);
                while clients.try_join_next().is_some() {}
                clients.spawn(ferryx_foundation::task::boxed(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    let mut line = String::new();
                    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                        let presented = transport_token_from_line(&line);
                        if !transport_token_matches(&token, presented.as_deref()) {
                            tracing::debug!(
                                "Agent state report rejected: token missing or invalid"
                            );
                            line.clear();
                            continue;
                        }
                        if let Some(report) = supervisor_report_line(&line) {
                            // The unix ingress's worker report, answered the same way.
                            let outcome = crate::hub_runtime::supervisor_worker_report(report).await;
                            let mut reply = outcome.to_string();
                            reply.push('\n');
                            if let Err(error) = write_half.write_all(reply.as_bytes()).await {
                                tracing::debug!(%error, "supervisor report client left before its reply");
                            }
                            crate::hub_runtime::announce_worker_report(&server.remote_state, &outcome);
                        } else if let Some((report, line)) = Self::parse_agent_state_line(&line) {
                            server
                                .ingest_agent_state_report(&states, &sessions, report, Some(line))
                                .await;
                        }
                        line.clear();
                    }
                }));
            }
        }))
    }
}
