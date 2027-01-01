//! Who may drive agent control, and the audit line each remote operation leaves.
//!
//! The grant is the existing machine-scope Control permission. There is no new scope variant.
//! `enabled` is the machine's "allow agent control" switch on top of that grant. It is off on a
//! fresh install until the owner's account pairs this machine with another device of his, or he
//! turns it on in Settings; one device can still be excluded while it is on. A saved choice is
//! never changed by pairing, so an owner who turned it off keeps it off.
//! The choice is persisted to `<data>/remote/agent-control.json` (0600). An install upgraded from
//! a build where agent control was always on keeps it on once, when a device already holds a
//! machine Control grant. The workspace operation journal is not reused. Its records become `OutcomeUnknown`
//! workspace operations on restart, which would mix supervisor keystrokes into worktree recovery.
//! This log keeps the device id, the operation and the outcome beside that journal instead.

use std::collections::{HashSet, VecDeque};
use std::path::Path;

use parking_lot::{Mutex, MutexGuard, RwLock};
use serde::{Deserialize, Serialize};

pub use ferryx_agent_control_proto::policy::{
    is_agent_control_refusal, AGENT_CONTROL_HTTP_BODY_MAX, AGENT_CONTROL_REFUSAL,
    AGENT_CONTROL_TIMEOUT_MAX_MS, REFUSAL_DETAIL,
};

use ferryx_foundation::scoped_contracts::{ScopeError, ScopeErrorCode};
use ferryx_remote_core::auth::{DeviceAccessScope, DeviceInfo, DevicePermission};

use super::{AgentControlOp, TeamMachineOp};
use ferryx_agent_detect::{
    refuse_unless_rollback_for, ProviderAdapter, ProviderCapability, ProviderRefusal,
};
pub use ferryx_daemon_client::agent_control::policy::{
    audit_op_name, audit_request, audit_session, audit_text, AgentControlSettings, AuditRecord,
    AUDIT_TEXT_MAX_CHARS,
};

/// A person who typed in the pane inside this window blocks supervisor input.
pub const HUMAN_TYPING_WINDOW_MS: u64 = 3_000;

/// The file, beside the remote auth store, that holds the agent-control setting.
pub const AGENT_CONTROL_FILE: &str = "agent-control.json";

/// The warning code logged when the setting file cannot be read. Agent control then stays off.
pub const AGENT_CONTROL_SETTINGS_UNREADABLE: &str = "AGENT_CONTROL_SETTINGS_UNREADABLE";

/// How many audit records the Settings card shows.
pub const AGENT_CONTROL_SETTINGS_AUDIT_LIMIT: usize = 50;

/// What `agent-control.json` holds. `enabled` is required: a file without it is unreadable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedAgentControl {
    pub enabled: bool,
    #[serde(default)]
    pub excluded_device_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restricted_device_ids: Option<Vec<String>>,
}

impl PersistedAgentControl {
    /// The one-step owner enablement: agent control on, and only `owner_device_ids` (the
    /// owner's own paired machine Control devices) allowed. Every other device, including one
    /// paired later, stays refused until the owner enables again. Devices the owner excluded
    /// by hand stay excluded.
    pub fn enabled_for_owner_devices(&self, owner_device_ids: &[String]) -> Self {
        let mut allowed: Vec<String> = owner_device_ids.to_vec();
        allowed.sort();
        allowed.dedup();
        Self {
            enabled: true,
            excluded_device_ids: self.excluded_device_ids.clone(),
            restricted_device_ids: Some(allowed),
        }
    }
}

#[derive(Debug)]
pub enum StoredAgentControl {
    Missing,
    Loaded(PersistedAgentControl),
    Unreadable(String),
}

pub fn read_persisted(path: &Path) -> StoredAgentControl {
    match std::fs::read(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => StoredAgentControl::Missing,
        Err(error) => StoredAgentControl::Unreadable(error.to_string()),
        Ok(bytes) => match serde_json::from_slice::<PersistedAgentControl>(&bytes) {
            Ok(saved) => StoredAgentControl::Loaded(saved),
            Err(error) => StoredAgentControl::Unreadable(error.to_string()),
        },
    }
}

#[derive(Debug)]
pub struct AgentControlPolicy {
    enabled: tokio::sync::watch::Sender<bool>,
    /// `None` allows every device that passes the scope and permission checks.
    /// `Some` allows only those device ids.
    restricted: RwLock<Option<HashSet<String>>>,
    /// Devices refused even while agent control is on.
    excluded: RwLock<HashSet<String>>,
    /// Held while a change is decided, saved and applied, so a default never lands over a choice
    /// the owner makes at the same moment.
    changing: Mutex<()>,
}

impl Default for AgentControlPolicy {
    fn default() -> Self {
        Self {
            enabled: tokio::sync::watch::Sender::new(false),
            restricted: RwLock::new(None),
            excluded: RwLock::new(HashSet::new()),
            changing: Mutex::new(()),
        }
    }
}

impl AgentControlPolicy {
    /// The policy saved at `path`. With no path the policy is the fresh default, off.
    ///
    /// A missing file is a fresh install unless `has_control_grant` reports a device that already
    /// holds a machine Control grant: that install ran a build where agent control was always on,
    /// so it stays on and `enabled: true` is written once. An unreadable file keeps control off.
    pub fn load(path: Option<&Path>, has_control_grant: impl FnOnce() -> bool) -> Self {
        let policy = Self::default();
        let Some(path) = path else {
            return policy;
        };
        match read_persisted(path) {
            StoredAgentControl::Loaded(saved) => policy.apply(&saved),
            StoredAgentControl::Missing => {
                if has_control_grant() {
                    let kept = PersistedAgentControl {
                        enabled: true,
                        ..PersistedAgentControl::default()
                    };
                    policy.apply(&kept);
                    tracing::info!(
                        path = %path.display(),
                        "agent control kept on for existing Control grant"
                    );
                    if let Err(error) =
                        ferryx_foundation::remote_paths::write_private_json(path, &kept)
                    {
                        tracing::warn!(
                            path = %path.display(),
                            %error,
                            "could not save the kept agent control setting; it is decided again on the next start"
                        );
                    }
                }
            }
            StoredAgentControl::Unreadable(error) => {
                tracing::warn!(
                    error_code = AGENT_CONTROL_SETTINGS_UNREADABLE,
                    path = %path.display(),
                    %error,
                    "agent control settings are unreadable; agent control stays off"
                );
            }
        }
        policy
    }

    pub fn permits(&self, device_id: &str) -> bool {
        if !self.enabled() {
            return false;
        }
        if self.excluded.read().contains(device_id) {
            return false;
        }
        match self.restricted.read().as_ref() {
            None => true,
            Some(allowed) => allowed.contains(device_id),
        }
    }

    pub fn enabled(&self) -> bool {
        *self.enabled.borrow()
    }

    /// Follows the switch, so a test waits for the change itself.
    #[cfg(any(test, feature = "test-support"))]
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<bool> {
        self.enabled.subscribe()
    }

    /// Serializes one change of the saved setting.
    pub fn begin_change(&self) -> MutexGuard<'_, ()> {
        self.changing.lock()
    }

    /// Whether the owner excluded this device by name. Checked even for the same-account
    /// machine peers the switch does not govern.
    pub fn excludes(&self, device_id: &str) -> bool {
        self.excluded.read().contains(device_id)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.send_replace(enabled);
    }

    pub fn restrict_to<I, S>(&self, ids: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        *self.restricted.write() = Some(ids.into_iter().map(Into::into).collect());
    }

    /// Replace the excluded devices.
    pub fn exclude<I, S>(&self, ids: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        *self.excluded.write() = ids.into_iter().map(Into::into).collect();
    }

    /// What would be written to `agent-control.json` now. Device ids are sorted.
    pub fn snapshot(&self) -> PersistedAgentControl {
        let mut excluded: Vec<String> = self.excluded.read().iter().cloned().collect();
        excluded.sort();
        let restricted = self.restricted.read().as_ref().map(|ids| {
            let mut ids: Vec<String> = ids.iter().cloned().collect();
            ids.sort();
            ids
        });
        PersistedAgentControl {
            enabled: self.enabled(),
            excluded_device_ids: excluded,
            restricted_device_ids: restricted,
        }
    }

    pub fn apply(&self, saved: &PersistedAgentControl) {
        *self.restricted.write() = saved
            .restricted_device_ids
            .as_ref()
            .map(|ids| ids.iter().cloned().collect());
        self.exclude(saved.excluded_device_ids.iter().cloned());
        self.set_enabled(saved.enabled);
    }
}

/// Whether this device may call agent control right now.
///
/// Mirror is refused for reads and mutations. View is refused for mutations. A device whose
/// agent-control capability is off is refused for both. The caller re-runs this on every write
/// with a freshly validated token, so a revoke between the two checks is a refusal.
pub fn authorize_agent_control(
    device: &DeviceInfo,
    mutation: bool,
    agent_control_allowed: bool,
) -> Result<(), ScopeError> {
    if device.access_scope != DeviceAccessScope::Machine {
        return Err(refusal(
            ScopeErrorCode::Forbidden,
            "a mirror device cannot use agent control",
        ));
    }
    if mutation && device.permission != DevicePermission::Control {
        return Err(refusal(
            ScopeErrorCode::Forbidden,
            "a view-only device cannot type into an agent pane",
        ));
    }
    if !agent_control_allowed {
        return Err(refusal(
            ScopeErrorCode::Forbidden,
            "this device is not allowed to control agents",
        ));
    }
    Ok(())
}

pub fn refusal(code: ScopeErrorCode, message: impl Into<String>) -> ScopeError {
    ScopeError {
        code,
        message: message.into(),
        retryable: false,
        details: serde_json::Value::Null,
    }
}

/// The provider gate a checkpoint restore runs before it touches a single byte on disk.
///
/// A restore that puts the filesystem back without rewinding the provider's conversation leaves
/// the two out of step, and nothing downstream can repair that. So the answer has to come from
/// the provider's declared capabilities (`agent_detect::adapter`), not from the fact that agent
/// control can type into the pane: control of a pane is not control of a conversation.
///
/// Conversation-identity precondition invariant: callers that supply `expected_conversation_id`
/// on `AgentControlOp::{Send, Deliver, ScheduledSend}` or MCP `ferryx_terminal_write` are guarded
/// against silent conversation/session rotation on the same PTY pane. The daemon checks the
/// latest observed `provider_session_id` before typing a single byte and fails closed with
/// `CONVERSATION_MISMATCH` (`{ expected, actual }`) or `CONVERSATION_IDENTITY_UNKNOWN` (and
/// remote paired hosts without `AGENT_CONTROL_CONVERSATION_GUARD_CAPABILITY` fail closed with
/// `CAPABILITY_UNSUPPORTED`), while callers omitting `expected_conversation_id` preserve existing
/// behavior.
///
/// Refusals are typed and non-retryable: a provider that did not declare rollback will not
/// declare it on the next attempt. An unknown provider is refused as well - a missing manifest is
/// not evidence that a conversation can be rewound.
pub fn authorize_provider_rollback(provider: &ProviderAdapter) -> Result<(), ScopeError> {
    provider
        .require(ProviderCapability::RollbackConversation)
        .map_err(provider_refusal)
}

/// [`authorize_provider_rollback`] for a provider named by id or alias, resolved against the
/// shipped manifests.
pub fn authorize_provider_rollback_by_id(provider: &str) -> Result<(), ScopeError> {
    refuse_unless_rollback_for(provider).map_err(provider_refusal)
}

/// The wire error a [`ProviderRefusal`] becomes. Kept beside the device checks above so a caller
/// has one refusal vocabulary, not two.
fn provider_refusal(reason: ProviderRefusal) -> ScopeError {
    match reason {
        // No manifest answers to the id: the restore cannot be evaluated at all.
        ProviderRefusal::UnknownProvider(provider) => refusal(
            ScopeErrorCode::NotFound,
            format!("unknown provider '{provider}': a restore cannot be planned for it"),
        ),
        // Known provider, declared no rollback: a typed "this provider cannot rewind".
        ProviderRefusal::MissingCapability {
            provider,
            capability,
        } => refusal(
            ScopeErrorCode::Unsupported,
            format!(
                "provider '{provider}' does not declare {}: restart the session instead of restoring it",
                capability.as_str()
            ),
        ),
    }
}

/// Clamp a wait budget. Zero is rejected. Anything above five minutes becomes five minutes.
pub fn clamp_wait_timeout(timeout_ms: u64) -> Result<u64, ScopeError> {
    if timeout_ms == 0 {
        return Err(refusal(
            ScopeErrorCode::InvalidRequest,
            "timeout must be at least 1ms and is clamped to 300000ms",
        ));
    }
    Ok(timeout_ms.min(AGENT_CONTROL_TIMEOUT_MAX_MS))
}

#[derive(Debug, Default)]
pub struct AgentControlAudit {
    records: Mutex<VecDeque<AuditRecord>>,
}

impl AgentControlAudit {
    pub fn record(&self, record: AuditRecord) {
        let mut records = self.records.lock();
        records.push_back(record);
        while records.len() > 1024 {
            records.pop_front();
        }
    }

    pub fn recent(&self) -> Vec<AuditRecord> {
        self.records.lock().iter().cloned().collect()
    }

    /// The newest `limit` records, newest first.
    pub fn latest(&self, limit: usize) -> Vec<AuditRecord> {
        self.records
            .lock()
            .iter()
            .rev()
            .take(limit)
            .cloned()
            .collect()
    }
}

/// Whether the machine's agent-control switch governs `op`. A plain inbox ask types nothing and is
/// how an agent reaches the person at all, so it stays allowed while the switch is off (A7). When
/// `deliver_to_session` is `true`, the ask delivers the clicked answer into the pane via `Deliver`
/// and MUST be governed by the exact same agent-control/pane-write switch as `Deliver`.
pub fn governed_by_switch(op: &AgentControlOp) -> bool {
    !matches!(op, AgentControlOp::Ask(payload) if !payload.deliver_to_session)
}

/// [`authorize_agent_control`] for one operation: the device's scope and permission always
/// apply, the switch only to the operations it governs.
pub fn authorize_agent_control_op(
    device: &DeviceInfo,
    op: &AgentControlOp,
    agent_control_allowed: bool,
) -> Result<(), ScopeError> {
    let mutation = op.is_input_mutation()
        || op
            .team_machine_op()
            .is_some_and(TeamMachineOp::is_state_mutation);
    authorize_agent_control(
        device,
        mutation,
        agent_control_allowed || !governed_by_switch(op),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_remote_core::auth::AuthManager;

    fn device(permission: DevicePermission, scope: DeviceAccessScope) -> DeviceInfo {
        DeviceInfo {
            id: "dev-1".into(),
            name: "phone".into(),
            permission,
            access_scope: scope,
            created_at: 0,
            last_seen_at: 0,
            revoked: false,
            installation_id: None,
            attach_public_key: None,
            account_machine_id: None,
            ssh_login_grant: false,
        }
    }

    #[test]
    fn mirror_is_refused_and_view_cannot_mutate_and_a_disabled_capability_is_refused() {
        let mirror = device(DevicePermission::Control, DeviceAccessScope::Mirror);
        assert_eq!(
            authorize_agent_control(&mirror, false, true)
                .unwrap_err()
                .code,
            ScopeErrorCode::Forbidden
        );
        let view = device(DevicePermission::View, DeviceAccessScope::Machine);
        assert!(authorize_agent_control(&view, false, true).is_ok());
        assert_eq!(
            authorize_agent_control(&view, true, true).unwrap_err().code,
            ScopeErrorCode::Forbidden
        );
        let control = device(DevicePermission::Control, DeviceAccessScope::Machine);
        assert_eq!(
            authorize_agent_control(&control, true, false)
                .unwrap_err()
                .code,
            ScopeErrorCode::Forbidden
        );
        assert!(authorize_agent_control(&control, true, true).is_ok());
    }

    #[test]
    fn a_revoked_token_fails_the_next_authorization_check() {
        let auth = AuthManager::new();
        let pin = auth
            .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
            .expect("machine control pin");
        let (token, device) = auth.exchange_pairing_code(&pin, "hub").expect("exchange");
        let check = || {
            let device = auth
                .validate_token(&token)
                .map_err(|_| refusal(ScopeErrorCode::Unauthorized, "revoked"))?;
            authorize_agent_control(&device, true, true)
        };
        assert!(check().is_ok());
        auth.revoke_device(&device.id).expect("revoke");
        assert_eq!(check().unwrap_err().code, ScopeErrorCode::Unauthorized);
    }

    #[test]
    fn the_policy_can_exclude_one_device_and_timeouts_clamp_at_five_minutes() {
        let policy = AgentControlPolicy::default();
        assert!(
            !policy.permits("dev-1"),
            "agent control is off until enabled"
        );
        policy.set_enabled(true);
        assert!(policy.permits("dev-1"));
        policy.exclude(["dev-1"]);
        assert!(!policy.permits("dev-1"));
        assert!(policy.permits("dev-2"));
        policy.exclude(Vec::<String>::new());
        policy.restrict_to(["other"]);
        assert!(!policy.permits("dev-1"));
        policy.set_enabled(false);
        policy.restrict_to(Vec::<String>::new());
        assert!(!policy.permits("other"));
        assert_eq!(
            clamp_wait_timeout(600_000).unwrap(),
            AGENT_CONTROL_TIMEOUT_MAX_MS
        );
        assert_eq!(
            clamp_wait_timeout(0).unwrap_err().code,
            ScopeErrorCode::InvalidRequest
        );
    }

    #[test]
    fn owner_enablement_admits_only_the_owner_devices_and_keeps_hand_exclusions() {
        let policy = AgentControlPolicy::default();
        let before = PersistedAgentControl {
            enabled: false,
            excluded_device_ids: vec!["owner-tablet".into()],
            restricted_device_ids: None,
        };
        let next = before.enabled_for_owner_devices(&[
            "owner-phone".into(),
            "owner-tablet".into(),
            "owner-phone".into(),
        ]);
        assert!(next.enabled);
        assert_eq!(
            next.restricted_device_ids,
            Some(vec!["owner-phone".to_string(), "owner-tablet".to_string()])
        );
        policy.apply(&next);
        assert!(policy.permits("owner-phone"));
        assert!(
            !policy.permits("owner-tablet"),
            "a hand exclusion survives enablement"
        );
        assert!(
            !policy.permits("someone-else"),
            "a non-owner device stays refused"
        );
        let none = before.enabled_for_owner_devices(&[]);
        policy.apply(&none);
        assert!(
            !policy.permits("owner-phone"),
            "no owner device means nobody is admitted"
        );
    }

    #[test]
    fn agent_control_is_off_until_enabled() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(AGENT_CONTROL_FILE);
        let fresh = AgentControlPolicy::load(Some(&path), || false);
        assert!(!fresh.enabled());
        assert!(!fresh.permits("dev-1"));
        assert!(
            !path.exists(),
            "a fresh install writes nothing until the owner chooses"
        );
        assert!(!AgentControlPolicy::load(None, || true).permits("dev-1"));
        fresh.set_enabled(true);
        assert!(fresh.permits("dev-1"));
    }

    #[test]
    fn a_corrupt_agent_control_file_keeps_agent_control_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(AGENT_CONTROL_FILE);
        std::fs::write(&path, b"{\"enabled\": tru").expect("write corrupt file");
        let policy = AgentControlPolicy::load(Some(&path), || true);
        assert!(
            !policy.permits("dev-1"),
            "an unreadable file never turns control on"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"{\"enabled\": tru",
            "the file is left for the owner"
        );
        std::fs::write(&path, b"{\"excludedDeviceIds\": []}").expect("write file without enabled");
        assert!(!AgentControlPolicy::load(Some(&path), || true).permits("dev-1"));
    }

    #[test]
    fn a_provider_without_rollback_is_refused_before_any_restore_touches_the_tree() {
        // The refusal is the gate T4 calls first. Every shipped provider declares nothing, so
        // every one of them must be refused; the code is `Unsupported`, not a retryable failure.
        for adapter in ferryx_agent_detect::shipped_adapters() {
            let error = authorize_provider_rollback(adapter)
                .expect_err("a provider that declares no rollback must be refused");
            assert_eq!(error.code, ScopeErrorCode::Unsupported);
            assert!(
                !error.retryable,
                "waiting does not make a conversation rewindable"
            );
            assert!(
                error.message.contains(&adapter.id),
                "the refusal names the provider: {}",
                error.message
            );
        }
        // By id, through the same shipped-manifest lookup a restore would use.
        let by_id =
            authorize_provider_rollback_by_id("claude").expect_err("claude declares no rollback");
        assert_eq!(by_id.code, ScopeErrorCode::Unsupported);
        // An id no manifest answers to is refused as unknown rather than assumed capable.
        let unknown = authorize_provider_rollback_by_id("no-such-agent")
            .expect_err("an unknown provider cannot be restored");
        assert_eq!(unknown.code, ScopeErrorCode::NotFound);
        assert!(!unknown.retryable);
    }

    #[test]
    fn audit_lines_keep_a_short_excerpt_of_what_was_typed() {
        let send = AgentControlOp::Send {
            session_id: "s".into(),
            text: "run   the\ntests\n".into(),
            request_id: None,
            expected_conversation_id: None,
            receipt: false,
        };
        let record = AuditRecord::for_op("hub", &send, "OK");
        assert_eq!(record.text.as_deref(), Some("run the tests"));
        assert!(record.is_input());
        assert!(record.at_ms > 0);

        let long = AgentControlOp::Send {
            session_id: "s".into(),
            text: "x".repeat(400),
            request_id: None,
            expected_conversation_id: None,
            receipt: false,
        };
        let excerpt = audit_text(&long).unwrap();
        assert_eq!(excerpt.chars().count(), AUDIT_TEXT_MAX_CHARS);
        assert!(excerpt.ends_with('…'));

        let answer =
            |answer: ferryx_remote_chat::types::ReferencePromptAnswer| AgentControlOp::Answer {
                session_id: "s".into(),
                prompt_id: "p".into(),
                screen_revision: "r".into(),
                answer,
                request_id: None,
            };
        assert_eq!(
            audit_text(&answer(ferryx_remote_chat::types::ReferencePromptAnswer {
                option_index: Some(0),
                ..Default::default()
            }))
            .as_deref(),
            Some("option 1")
        );
        assert_eq!(
            audit_text(&answer(ferryx_remote_chat::types::ReferencePromptAnswer {
                custom_text: Some("use the cache".into()),
                ..Default::default()
            }))
            .as_deref(),
            Some("use the cache")
        );
        let read = AuditRecord::for_op(
            "hub",
            &AgentControlOp::Read {
                session_id: "s".into(),
            },
            "OK",
        );
        assert_eq!(read.text, None);
        assert!(!read.is_input());
    }

    #[test]
    fn ask_user_deliver_to_session_policy_parity() {
        use ferryx_agent_control_proto::{AskHold, AskPayload};

        let plain_ask = AgentControlOp::Ask(AskPayload {
            request_id: "ask-plain".into(),
            session_id: "s-1".into(),
            question: "Which branch?".into(),
            options: vec!["main".into(), "dev".into()],
            expires_at_ms: None,
            deliver_to_session: false,
            expected_conversation_id: None,
            hold: AskHold {
                blocking: true,
                replace_key: None,
                secret_request: None,
            },
        });
        let deliver_ask = AgentControlOp::Ask(AskPayload {
            request_id: "ask-deliver".into(),
            session_id: "s-1".into(),
            question: "Deploy?".into(),
            options: vec!["Yes".into(), "No".into()],
            expires_at_ms: None,
            deliver_to_session: true,
            expected_conversation_id: Some("conv-A".into()),
            hold: AskHold {
                blocking: true,
                replace_key: None,
                secret_request: None,
            },
        });
        let deliver_op = AgentControlOp::Deliver {
            session_id: "s-1".into(),
            text: "Yes".into(),
            request_id: "del-1".into(),
            observe_ms: 0,
            expected_conversation_id: Some("conv-A".into()),
        };

        let control_machine = device(DevicePermission::Control, DeviceAccessScope::Machine);
        let view_machine = device(DevicePermission::View, DeviceAccessScope::Machine);
        let control_mirror = device(DevicePermission::Control, DeviceAccessScope::Mirror);

        // Plain Ask is NOT governed by the switch: allowed even when PTY typing is disabled.
        assert!(!governed_by_switch(&plain_ask));
        assert!(authorize_agent_control_op(&control_machine, &plain_ask, false).is_ok());

        // Ask with deliver_to_session: true MUST enforce the exact same policy as Deliver:
        // governed by switch, forbidden when switch off, forbidden for View/Mirror, allowed for Machine+Control+switch on.
        assert!(governed_by_switch(&deliver_ask));
        assert_eq!(
            governed_by_switch(&deliver_ask),
            governed_by_switch(&deliver_op)
        );

        for (dev, allowed) in [
            (&control_machine, false),
            (&control_machine, true),
            (&view_machine, true),
            (&view_machine, false),
            (&control_mirror, true),
        ] {
            let ask_res = authorize_agent_control_op(dev, &deliver_ask, allowed);
            let del_res = authorize_agent_control_op(dev, &deliver_op, allowed);
            assert_eq!(
                ask_res.is_ok(),
                del_res.is_ok(),
                "deliver_to_session Ask must match Deliver policy for {dev:?} allowed={allowed}"
            );
            if let (Err(a_err), Err(d_err)) = (ask_res, del_res) {
                assert_eq!(a_err.code, d_err.code);
            }
        }
        assert!(authorize_agent_control_op(&control_machine, &deliver_ask, false).is_err());
        assert!(authorize_agent_control_op(&view_machine, &deliver_ask, true).is_err());
        assert!(authorize_agent_control_op(&control_mirror, &deliver_ask, true).is_err());
        assert!(authorize_agent_control_op(&control_machine, &deliver_ask, true).is_ok());
    }
}
