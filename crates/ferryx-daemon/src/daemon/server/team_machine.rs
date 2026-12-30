use crate::daemon::protocol::*;
use crate::ssh::helper_runtime::agent_guard_core::{
    self as guard, GuardAction, GuardMode, GuardRule, GuardRuleSnapshot, GuardSettings,
    LoadedGuardRules, Severity,
};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use std::path::{Path, PathBuf};

fn failure(code: &str, message: impl Into<String>) -> DaemonResponse {
    DaemonResponse::Error {
        message: message.into(),
        code: Some(code.to_owned()),
        details: None,
    }
}

fn ipc_failure(error: IpcError) -> DaemonResponse {
    DaemonResponse::Error {
        message: error.message,
        code: Some(error.code.to_string()),
        details: error.details,
    }
}

fn data_dir() -> Result<PathBuf, IpcError> {
    crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))
        .ok_or_else(|| IpcError::internal("Ferryx data directory unavailable"))
}

fn wire_action(action: GuardAction) -> AgentGuardAction {
    match action {
        GuardAction::Allow | GuardAction::Log => AgentGuardAction::Allow,
        GuardAction::Warn => AgentGuardAction::Warn,
        GuardAction::Ask => AgentGuardAction::Ask,
        GuardAction::Deny => AgentGuardAction::Deny,
    }
}

pub fn wire_rule(rule: &GuardRule) -> AgentGuardRule {
    AgentGuardRule {
        id: rule.id.clone(),
        pattern: rule.match_pattern.clone(),
        action: wire_action(rule.action),
        provider: None,
    }
}

/// A wire rule as the guard evaluates it. The snapshot has no per-provider scope, so a rule
/// limited to one provider is refused rather than applied to every provider.
pub fn guard_rule(rule: AgentGuardRule) -> Result<GuardRule, IpcError> {
    if rule.provider.is_some() {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "per-provider guard rules are not supported",
        ));
    }
    let (action, severity) = match rule.action {
        AgentGuardAction::Allow => (GuardAction::Allow, Severity::Allow),
        AgentGuardAction::Warn => (GuardAction::Warn, Severity::Warn),
        AgentGuardAction::Ask => (GuardAction::Ask, Severity::Warn),
        AgentGuardAction::Deny => (GuardAction::Deny, Severity::Block),
    };
    Ok(GuardRule {
        id: rule.id,
        match_pattern: rule.pattern,
        unless_pattern: None,
        tools: Vec::new(),
        cwd_prefix: None,
        shell_aware: true,
        primary_checkout_only: false,
        severity,
        action,
        say: String::new(),
        locked: false,
    })
}

/// Serializes snapshot writers inside this daemon, so a compare-and-set reads the revision
/// it replaces.
static GUARD_WRITE: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

fn wire_settings(loaded: &LoadedGuardRules) -> AgentGuardSettings {
    AgentGuardSettings {
        mode: match loaded.settings.mode {
            GuardMode::Off => AgentGuardMode::Off,
            GuardMode::Warn => AgentGuardMode::Warn,
            GuardMode::Enforce => AgentGuardMode::Enforce,
        },
        opaque_shell: wire_action(loaded.opaque_shell_action()),
    }
}

/// The guard settings in effect under the snapshot at `path`. Blocking.
pub fn read_guard_settings(path: &Path) -> AgentGuardSettings {
    wire_settings(&guard::read_snapshot(path, crate::agent_accounts::now_ms()))
}

/// Stores the guard settings in the snapshot at `path`, beside the owner's rules. Blocking.
pub fn write_guard_settings(
    path: &Path,
    settings: AgentGuardSettings,
) -> Result<AgentGuardSettings, IpcError> {
    let settings = GuardSettings {
        mode: match settings.mode {
            AgentGuardMode::Off => GuardMode::Off,
            AgentGuardMode::Warn => GuardMode::Warn,
            AgentGuardMode::Enforce => GuardMode::Enforce,
        },
        opaque_shell: Some(match settings.opaque_shell {
            AgentGuardAction::Allow => GuardAction::Allow,
            AgentGuardAction::Warn => GuardAction::Warn,
            AgentGuardAction::Ask => GuardAction::Ask,
            AgentGuardAction::Deny => GuardAction::Deny,
        }),
    };
    let _writer = GUARD_WRITE.lock();
    guard::write_settings(path, settings, crate::agent_accounts::now_ms())
        .map(|loaded| wire_settings(&loaded))
        .map_err(|code| {
            IpcError::internal(format!(
                "The guard rules file {} could not be changed: {code}",
                path.display()
            ))
        })
}

pub(super) async fn agent_guard_get() -> DaemonResponse {
    guard_settings_answer(|path| Ok(read_guard_settings(path))).await
}

pub(super) async fn agent_guard_set(settings: AgentGuardSettings) -> DaemonResponse {
    guard_settings_answer(move |path| write_guard_settings(path, settings)).await
}

async fn guard_settings_answer(
    run: impl FnOnce(&Path) -> Result<AgentGuardSettings, IpcError> + Send + 'static,
) -> DaemonResponse {
    let answer = ferryx_foundation::blocking::run_blocking(move || {
        run(&crate::daemon::agent_extension::agent_guard_snapshot_path(
            &data_dir()?,
        ))
    })
    .await;
    match answer {
        Ok(settings) => DaemonResponse::AgentGuardOk { settings },
        Err(error) => ipc_failure(error),
    }
}

/// The host-wide rules every pane's hook reads, baseline rules included. Every session runs
/// under them, so `session_id` names no narrower set.
pub(super) async fn agent_guard_rules_get(request: AgentGuardRulesGetReq) -> DaemonResponse {
    let answer = ferryx_foundation::blocking::run_blocking(move || {
        let path = crate::daemon::agent_extension::agent_guard_snapshot_path(&data_dir()?);
        Ok(guard::read_snapshot(&path, crate::agent_accounts::now_ms()))
    })
    .await;
    match answer {
        Ok(loaded) => DaemonResponse::AgentGuardRulesOk {
            response: AgentGuardRulesResp {
                request_id: request.request_id,
                revision: loaded.revision.unwrap_or(0),
                rules: loaded.rules.iter().map(wire_rule).collect(),
            },
        },
        Err(error) => ipc_failure(error),
    }
}

/// Publishes a new snapshot one revision past the stored one. `expected_revision` refuses
/// the write with `REQUEST_CONFLICT` when another writer got there first.
pub(super) async fn agent_guard_rules_set(request: AgentGuardRulesSetReq) -> DaemonResponse {
    let AgentGuardRulesSetReq {
        request_id,
        rules,
        expected_revision,
    } = request;
    let rules = match rules
        .into_iter()
        .map(guard_rule)
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(rules) => rules,
        Err(error) => return ipc_failure(error),
    };
    let answer = ferryx_foundation::blocking::run_blocking(move || {
        let path = crate::daemon::agent_extension::agent_guard_snapshot_path(&data_dir()?);
        let _writer = GUARD_WRITE.lock();
        let now_ms = crate::agent_accounts::now_ms();
        let stored = guard::read_snapshot(&path, now_ms);
        let current = stored.revision.unwrap_or(0);
        if expected_revision.is_some_and(|expected| expected != current) {
            return Ok(None);
        }
        let snapshot = GuardRuleSnapshot::new(current + 1, None, rules)
            .and_then(|snapshot| snapshot.with_settings(stored.settings))
            .map_err(IpcError::internal)?;
        snapshot.write_atomic(&path).map_err(IpcError::internal)?;
        Ok(Some(guard::read_snapshot(&path, now_ms)))
    })
    .await;
    match answer {
        Ok(Some(loaded)) => DaemonResponse::AgentGuardRulesOk {
            response: AgentGuardRulesResp {
                request_id,
                revision: loaded.revision.unwrap_or(0),
                rules: loaded.rules.iter().map(wire_rule).collect(),
            },
        },
        Ok(None) => failure(
            "REQUEST_CONFLICT",
            "the guard rules changed since that revision",
        ),
        Err(error) => ipc_failure(error),
    }
}

/// The most likely session behind a commit in a registered workspace, from `ferryx why`'s
/// own ranking. A token the commit carries is a recorded attribution; file overlap is
/// inferred.
pub(super) async fn commit_owner_resolve(
    registry: &crate::worktree::WorkspaceRegistry,
    request: CommitOwnerResolveReq,
) -> DaemonResponse {
    let repo = match registry.repo_root(&request.repo_id) {
        Ok(repo) => repo,
        Err(error) => return ipc_failure(error.into()),
    };
    let sha = request.commit_sha.clone();
    let report = ferryx_foundation::blocking::run_blocking(move || {
        let state = crate::attribution::companion_state_path(&data_dir()?);
        Ok(crate::attribution::why(
            std::ffi::OsStr::new("git"),
            &repo,
            &sha,
            &state,
            crate::attribution::DEFAULT_WINDOW_MS,
        ))
    })
    .await;
    let report = match report {
        Ok(Ok(report)) => report,
        Ok(Err(error)) => return failure(error.code(), error.to_string()),
        Err(error) => return ipc_failure(error),
    };
    let owner = report.candidates.into_iter().find_map(|candidate| {
        Some(CommitOwner {
            session_id: candidate.session_id?,
            agent: candidate.agent,
            provider_session_id: None,
            confidence: match candidate.source {
                crate::attribution::AttributionSource::Trailer
                | crate::attribution::AttributionSource::Note => CommitOwnerConfidence::Recorded,
                crate::attribution::AttributionSource::FileOverlap => {
                    CommitOwnerConfidence::Inferred
                }
            },
        })
    });
    DaemonResponse::CommitOwnerResolveOk {
        response: CommitOwnerResolveResp {
            request_id: request.request_id,
            commit_sha: report.sha,
            owner,
        },
    }
}

/// One page of the indexed history of every provider (or the named ones), sanitized exactly
/// as the remote history search is.
pub(super) async fn history_search(request: HistorySearchCrossProviderReq) -> DaemonResponse {
    let HistorySearchCrossProviderReq {
        request_id,
        query,
        providers,
        limit,
        cursor,
    } = request;
    let single = match providers.as_slice() {
        [provider] => Some(provider.clone()),
        _ => None,
    };
    let page = ferryx_foundation::blocking::run_blocking(move || {
        ferryx_remote_gateway::remote_ipc::agent_history::search_for_remote(
            crate::agent_history::history::index::IndexedSearchQuery {
                provider: single.as_deref(),
                account_id: None,
                cwd: None,
                tags: &[],
                human_only: false,
                query: &query,
                cursor: cursor.as_deref(),
                limit: usize::try_from(limit).unwrap_or(usize::MAX),
            },
        )
    })
    .await;
    let page = match page {
        Ok(page) => page,
        Err(error) => return ipc_failure(error),
    };
    let hits = page
        .items
        .into_iter()
        .filter_map(|hit| {
            let provider = serde_json::to_value(hit.entry.provider)
                .ok()?
                .as_str()?
                .to_owned();
            (providers.is_empty() || providers.contains(&provider)).then(|| HistorySearchHit {
                provider,
                session_id: hit.entry.provider_session.id,
                title: None,
                snippet: hit.snippet.text,
                updated_at_ms: u64::try_from(hit.timestamp_ms).unwrap_or(0),
            })
        })
        .collect();
    DaemonResponse::HistorySearchCrossProviderOk {
        response: HistorySearchCrossProviderResp {
            request_id,
            hits,
            next_cursor: page.next_cursor,
            partial: page.partial,
        },
    }
}

pub fn account_provider(name: &str) -> Result<crate::agent_accounts::AccountProvider, IpcError> {
    serde_json::from_value(serde_json::Value::String(name.to_owned())).map_err(|_| {
        IpcError::new(
            IpcErrorCode::InvalidArgument,
            format!("unknown account provider {name}"),
        )
    })
}

/// The stored profiles (of one provider, when named) and that provider's fallback chain.
/// The store keeps no email hint, so none is reported.
fn profiles_view(
    store: &crate::agent_accounts::AgentAccountStore,
    request_id: String,
    provider: Option<crate::agent_accounts::AccountProvider>,
) -> Result<AccountProfilesListResp, IpcError> {
    let file = store.load()?;
    let profiles = file
        .profiles
        .iter()
        .filter(|profile| provider.is_none_or(|wanted| profile.provider == wanted))
        .map(|profile| AccountProfile {
            id: profile.id.clone(),
            provider: profile.provider.as_str().to_owned(),
            label: profile.label.clone(),
            email_hint: None,
        })
        .collect();
    let chain = provider
        .and_then(|provider| file.fallback_chains.get(&provider).cloned())
        .unwrap_or_default();
    Ok(AccountProfilesListResp {
        request_id,
        profiles,
        chain,
    })
}

/// Every `AccountProfiles*` request against the account store, answered with the view after it.
pub(super) async fn account_profiles(request: DaemonRequest) -> DaemonResponse {
    let answer = ferryx_foundation::blocking::run_blocking(move || {
        let store = crate::agent_accounts::AgentAccountStore::from_env()?;
        match request {
            DaemonRequest::AccountProfilesList { request } => {
                let provider = request
                    .provider
                    .as_deref()
                    .map(account_provider)
                    .transpose()?;
                profiles_view(&store, request.request_id, provider)
            }
            DaemonRequest::AccountProfilesUpsert { request } => {
                let provider = account_provider(&request.profile.provider)?;
                store.upsert(
                    crate::agent_accounts::UpsertAccountRequest {
                        id: request.profile.id,
                        provider,
                        label: Some(request.profile.label),
                        enabled: None,
                        claude_usage_probe_opt_in: None,
                    },
                    crate::agent_accounts::now_ms(),
                )?;
                profiles_view(&store, request.request_id, Some(provider))
            }
            DaemonRequest::AccountProfilesDelete { request } => {
                store.delete(&request.profile_id)?;
                profiles_view(&store, request.request_id, None)
            }
            DaemonRequest::AccountProfilesSetChain { request } => {
                let provider = account_provider(&request.provider)?;
                store.set_chain(provider, &request.chain)?;
                profiles_view(&store, request.request_id, Some(provider))
            }
            _ => Err(IpcError::internal("not an account profiles request")),
        }
    })
    .await;
    match answer {
        Ok(response) => DaemonResponse::AccountProfilesOk { response },
        Err(error) => ipc_failure(error),
    }
}

/// The input fence the host holds for one sequenced input stream.
pub(super) fn input_ack_snapshot(key: &crate::remote::input_ack::InputStreamKey) -> DaemonResponse {
    let authority = crate::remote::server::input_ack_authority().lock();
    DaemonResponse::TerminalInputAckSnapshotOk {
        snapshot: authority
            .stream(key)
            .map(|stream| TerminalInputAckSnapshotResp {
                session_id: key.backend_session_id.clone(),
                pty_incarnation: key.pty_incarnation.clone(),
                input_epoch: key.input_epoch,
                accepted_seq: stream.accepted_seq,
                committed_seq: stream.committed_seq,
            }),
    }
}
