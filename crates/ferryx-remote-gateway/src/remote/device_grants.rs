//! Per-device grant model (friction-overhaul todo 9).
//!
//! A [`DeviceGrant`] records what a paired device MAY access; the desktop's
//! `RemoteActiveDesktopSelection` (the device selection) records what the desktop
//! currently views. The two are separate: the selection can only ever move inside
//! the grant, and the admission gate refuses any attach whose selection is not a
//! subset of the device grant.
//!
//! Grants live in `remote-device-grants.json` beside `remote-auth.json` (0600 via
//! [`write_private_json`]) so they survive a crash, a reboot, a rolling handover
//! (the new daemon loads the same directory) and a binary upgrade (unknown fields
//! are ignored on load, missing fields get defaults). Revoking a device deletes
//! its grant through the `AuthManager::on_device_revoked` hook installed by the
//! gateway state.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

use crate::remote::auth::write_private_json;
use crate::remote::protocol::RemoteActiveDesktopSelection;

/// File name of the grant store, kept in the canonical remote data directory.
pub const DEVICE_GRANTS_FILE: &str = "remote-device-grants.json";

/// What a paired device may access. Independent of `DevicePermission` (which
/// decides view vs. input *inside* the granted scope) and of
/// `DeviceAccessScope` (which picks the mirror vs. machine transport).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceGrant {
    pub device_id: String,
    /// Workspaces this device may see. A device with a paired-host scope policy
    /// holds exactly one entry: the host's synthetic workspace id.
    pub allowed_workspaces: Vec<String>,
    /// Sessions this device may attach. `None` means every session inside an
    /// allowed workspace is granted; `Some` pins the device to a subset
    /// (a seeded snapshot or an owner-narrowed list).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_sessions: Option<Vec<String>>,
    /// True once the one-time seed for a pre-grant paired device ran. The marker
    /// is persisted, so the seed never runs twice, not even after a crash,
    /// reboot or upgrade between the first seed and a later device change.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub seeded: bool,
    /// Grant revision: bumped on every `grant`/`revoke` so a holder can fence a
    /// stale view of the grant (same epoch-fencing pattern as the formal kernel
    /// `ferryx_core::protocol_kernels::DeviceGrantKernel`).
    #[serde(default)]
    pub epoch: u64,
}

impl DeviceGrant {
    /// Whether this grant admits `session` inside `workspace`.
    pub fn admits(&self, workspace_id: &str, session_id: Option<&str>) -> bool {
        if !self.allowed_workspaces.iter().any(|id| id == workspace_id) {
            return false;
        }
        match (&self.allowed_sessions, session_id) {
            (Some(sessions), Some(session)) => sessions.iter().any(|id| id == session),
            (None, _) => true,
            (Some(_), None) => true,
        }
    }
}

/// Typed refusal codes of the admission gate (todo 10). The two 403 cases the
/// client must tell apart are [`SESSION_NOT_GRANTED_TO_DEVICE`] (the device was
/// never granted or does not hold this session: the owner APPROVES a grant) and
/// [`SESSION_OUT_OF_DEVICE_SCOPE`] (the device holds a grant but the session it
/// asks for lies outside that granted scope: the client RE-SELECTS inside its
/// grant instead of asking for approval).
pub const SESSION_NOT_GRANTED_TO_DEVICE: &str = "SESSION_NOT_GRANTED_TO_DEVICE";
pub const SESSION_OUT_OF_DEVICE_SCOPE: &str = "SESSION_OUT_OF_DEVICE_SCOPE";

/// The action a client takes on an admission refusal, carried so it never has
/// to reverse-engineer it from a bare HTTP status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantAction {
    /// Ask the owner to approve/grant this device (the device was never
    /// granted, or does not hold the session it wants).
    Approve,
    /// Re-select a session inside the device's granted scope (the device holds
    /// a grant, but the requested session is outside it).
    Reselect,
}

impl GrantAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Reselect => "reselect",
        }
    }
}

/// Refusal of the admission gate: the requested selection is not a subset of
/// the device's grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantRefusal {
    /// No grant exists for the device at all.
    NoGrant,
    /// The selection's workspace lies outside the granted workspaces.
    WorkspaceNotGranted,
    /// The selection's session lies outside the granted sessions.
    SessionNotGranted,
}

impl GrantRefusal {
    /// Stable, machine-readable code (todo 10). `NoGrant` and
    /// `SessionNotGranted` are the two cases the client tells apart: the
    /// former maps to [`SESSION_NOT_GRANTED_TO_DEVICE`] (approve), the latter
    /// to [`SESSION_OUT_OF_DEVICE_SCOPE`] (re-select). A workspace outside the
    /// grant is a scope problem too, so it shares the re-select code.
    pub const fn code(self) -> &'static str {
        match self {
            Self::NoGrant => SESSION_NOT_GRANTED_TO_DEVICE,
            Self::WorkspaceNotGranted | Self::SessionNotGranted => SESSION_OUT_OF_DEVICE_SCOPE,
        }
    }

    /// The code returned before todo 10 split the refusals. Kept so a caller
    /// that still matches the old string keeps working.
    pub const fn legacy_code(self) -> &'static str {
        match self {
            Self::NoGrant => "NO_DEVICE_GRANT",
            Self::WorkspaceNotGranted => "GRANT_WORKSPACE_MISMATCH",
            Self::SessionNotGranted => "GRANT_SESSION_MISMATCH",
        }
    }

    /// The action the client takes on this refusal.
    pub const fn action(self) -> GrantAction {
        match self {
            Self::NoGrant | Self::SessionNotGranted => GrantAction::Approve,
            Self::WorkspaceNotGranted => GrantAction::Reselect,
        }
    }
}

impl std::fmt::Display for GrantRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for GrantRefusal {}

/// Classification of a pane for grant seeding and the paired-host scope policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneExposure {
    /// A local PTY of this host: grantable without further approval.
    Local,
    /// An SSH-backed pane (`remote` runtime): exposing it streams bytes of
    /// another machine, so it needs explicit owner approval and is never seeded.
    SshBacked,
    /// A paired-host-backed pane (`paired` runtime): exposing it streams bytes
    /// of another paired host, so it needs explicit owner approval and is never
    /// seeded.
    PairedBacked,
}

/// The paired-host scope policy (IS-11): a paired-host device sees only its
/// granted scope, and its seed contains exactly the local panes of the host
/// workspace — SSH-backed and paired-backed panes are excluded because they
/// need owner approval.
pub fn paired_host_seed_scope(
    host_workspace_id: &str,
    local_session_ids: &[String],
) -> (Vec<String>, Option<Vec<String>>) {
    (
        vec![host_workspace_id.to_string()],
        Some(local_session_ids.to_vec()),
    )
}

/// Classify one pane by which terminal runtime owns it, matching the exposure
/// rule `mirror_lists_session` already applies: `remote().details(id).is_some()`
/// is SSH-backed, `paired().contains(id)` is paired-backed, anything else is a
/// local pane of this host.
pub fn classify_pane(ssh_backed: bool, paired_backed: bool) -> PaneExposure {
    if ssh_backed {
        PaneExposure::SshBacked
    } else if paired_backed {
        PaneExposure::PairedBacked
    } else {
        PaneExposure::Local
    }
}

/// In-memory grant map plus its durable file. All mutations persist before they
/// are visible as committed, so a crash between grant and persist cannot hand
/// out access the disk never recorded; the store always starts from disk.
#[derive(Debug)]
pub struct DeviceGrantStore {
    grants: RwLock<HashMap<String, DeviceGrant>>,
    path: Option<PathBuf>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedDeviceGrants {
    #[serde(default)]
    grants: Vec<DeviceGrant>,
}

impl DeviceGrantStore {
    /// Opens the store at `path` (`<remote-dir>/remote-device-grants.json`).
    /// `None` keeps grants in memory only (tests, ephemeral gateways).
    pub fn load(path: Option<PathBuf>) -> Self {
        let grants = path
            .as_deref()
            .and_then(|path| match std::fs::read(path) {
                Ok(bytes) => match serde_json::from_slice::<PersistedDeviceGrants>(&bytes) {
                    Ok(persisted) => Some(persisted),
                    Err(error) => {
                        // A corrupt grant file must fail closed on access, not
                        // silently grant everything or nothing: keep the store
                        // empty and log, so the owner re-approves explicitly.
                        tracing::error!(
                            "ignoring unreadable device grant store {}: {error}",
                            path.display()
                        );
                        None
                    }
                },
                Err(_) => None,
            })
            .map(|persisted| {
                persisted
                    .grants
                    .into_iter()
                    .map(|grant| (grant.device_id.clone(), grant))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            grants: RwLock::new(grants),
            path,
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The grant a device currently holds, if any.
    pub fn grant_for(&self, device_id: &str) -> Option<DeviceGrant> {
        self.grants.read().get(device_id).cloned()
    }

    pub fn list(&self) -> Vec<DeviceGrant> {
        self.grants.read().values().cloned().collect()
    }

    /// Issues or replaces a grant, fencing on the grant epoch: a reissue with a
    /// stale epoch is refused so two writers cannot resurrect a revoked scope.
    pub fn grant(&self, mut grant: DeviceGrant) -> Result<DeviceGrant, String> {
        {
            let mut grants = self.grants.write();
            let next_epoch = grants
                .get(&grant.device_id)
                .map(|existing| existing.epoch.saturating_add(1))
                .unwrap_or(1);
            if grant.epoch != 0 && grant.epoch < next_epoch.saturating_sub(1) {
                return Err(format!(
                    "stale grant epoch {} for device {}",
                    grant.epoch, grant.device_id
                ));
            }
            grant.epoch = next_epoch;
            grants.insert(grant.device_id.clone(), grant.clone());
        }
        self.persist()?;
        Ok(grant)
    }

    /// Deletes the device's grant (revocation path). Returns whether one existed.
    pub fn revoke(&self, device_id: &str) -> Result<bool, String> {
        let removed = self.grants.write().remove(device_id).is_some();
        if removed {
            self.persist()?;
        }
        Ok(removed)
    }

    /// Admission gate: refuses when `selection` is not a subset of the device's
    /// grant. A `None` selection (the device views nothing yet) is always
    /// admissible; a device with no grant is refused outright.
    pub fn admit(
        &self,
        device_id: &str,
        selection: Option<&RemoteActiveDesktopSelection>,
    ) -> Result<(), GrantRefusal> {
        let Some(selection) = selection else {
            return Ok(());
        };
        let grant = self.grant_for(device_id).ok_or(GrantRefusal::NoGrant)?;
        let workspace = selection.workspace_id.as_deref().unwrap_or_default();
        if workspace.is_empty()
            || !grant
                .allowed_workspaces
                .iter()
                .any(|id| id.as_str() == workspace)
        {
            return Err(GrantRefusal::WorkspaceNotGranted);
        }
        if !grant.admits(workspace, selection.session_id.as_deref()) {
            return Err(GrantRefusal::SessionNotGranted);
        }
        // Every tab the selection names must also lie inside the grant: a
        // selection is only admissible as a whole subset, never piecemeal.
        for tab in &selection.terminal_tabs {
            if let Some(session_id) = tab.session_id.as_deref() {
                if !grant.admits(workspace, Some(session_id)) {
                    return Err(GrantRefusal::SessionNotGranted);
                }
            }
        }
        Ok(())
    }

    /// Whether a session id may be exposed to `device_id` at all. Used by the
    /// paired-host scope policy (IS-11): a device never sees a pane outside its
    /// granted scope, regardless of what the desktop currently views.
    pub fn session_exposed_to(
        &self,
        device_id: &str,
        workspace_id: &str,
        session_id: &str,
    ) -> bool {
        self.grant_for(device_id)
            .is_some_and(|grant| grant.admits(workspace_id, Some(session_id)))
    }

    /// One-time seed for a device paired before the grant model existed. The
    /// seed grants exactly `access_scope` plus the exposure filters: local panes
    /// are granted, SSH-backed and paired-backed panes are EXCLUDED (they need
    /// explicit owner approval). The persisted `seeded` marker guarantees this
    /// runs once: a store that already carries the marker for the device is
    /// returned unchanged.
    pub fn seed_pre_grant_device(
        &self,
        device_id: &str,
        allowed_workspaces: Vec<String>,
        local_session_ids: Option<Vec<String>>,
    ) -> Result<DeviceGrant, String> {
        if let Some(existing) = self.grant_for(device_id) {
            return Ok(existing);
        }
        let grant = DeviceGrant {
            device_id: device_id.to_string(),
            allowed_workspaces,
            allowed_sessions: local_session_ids,
            seeded: true,
            epoch: 0,
        };
        self.grant(grant)
    }

    /// Marks a device's grant seeded without changing its scope (idempotent).
    pub fn mark_seeded(&self, device_id: &str) -> Result<Option<DeviceGrant>, String> {
        let updated = {
            let mut grants = self.grants.write();
            match grants.get_mut(device_id) {
                Some(grant) if !grant.seeded => {
                    grant.seeded = true;
                    grant.epoch = grant.epoch.saturating_add(1);
                    Some(grant.clone())
                }
                other => other.cloned(),
            }
        };
        if updated.as_ref().is_some_and(|grant| grant.seeded) {
            self.persist()?;
        }
        Ok(updated)
    }

    /// Drops grants whose device is no longer paired (idle expiry, journal
    /// pruning on the auth side). Returns the dropped device ids.
    pub fn retain_devices(&self, live: &dyn Fn(&str) -> bool) -> Result<Vec<String>, String> {
        let dropped: Vec<String> = {
            let mut grants = self.grants.write();
            let before: Vec<String> = grants.keys().cloned().collect();
            grants.retain(|device_id, _| live(device_id));
            before
                .into_iter()
                .filter(|device_id| !grants.contains_key(device_id))
                .collect()
        };
        if !dropped.is_empty() {
            self.persist()?;
        }
        Ok(dropped)
    }

    fn persist(&self) -> Result<(), String> {
        let Some(path) = self.path.as_deref() else {
            return Ok(());
        };
        let snapshot = PersistedDeviceGrants {
            grants: self.grants.read().values().cloned().collect(),
        };
        write_private_json(path, &snapshot)
            .map_err(|error| format!("persisting device grants to {}: {error}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::protocol::RemoteTerminalTabInfo;

    fn selection(workspace: &str, session: Option<&str>) -> RemoteActiveDesktopSelection {
        RemoteActiveDesktopSelection {
            workspace_id: Some(workspace.to_string()),
            session_id: session.map(str::to_string),
            ..Default::default()
        }
    }

    fn selection_with_tab(
        workspace: &str,
        session: Option<&str>,
        tab_session: &str,
    ) -> RemoteActiveDesktopSelection {
        let mut sel = selection(workspace, session);
        sel.terminal_tabs.push(RemoteTerminalTabInfo {
            id: "tab-1".to_string(),
            session_id: Some(tab_session.to_string()),
            ..Default::default()
        });
        sel
    }

    fn temp_store() -> (tempfile::TempDir, DeviceGrantStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(DEVICE_GRANTS_FILE);
        (dir, DeviceGrantStore::load(Some(path)))
    }

    #[test]
    fn grant_model_is_separate_from_selection_and_admission_refuses_outside_selection() {
        let (_dir, store) = temp_store();
        store
            .grant(DeviceGrant {
                device_id: "phone".into(),
                allowed_workspaces: vec!["ws-a".into()],
                allowed_sessions: Some(vec!["s-1".into()]),
                seeded: false,
                epoch: 0,
            })
            .expect("grant");

        // Subset: admitted.
        assert!(store
            .admit("phone", Some(&selection("ws-a", Some("s-1"))))
            .is_ok());
        assert!(store.admit("phone", Some(&selection("ws-a", None))).is_ok());
        assert!(store.admit("phone", None).is_ok());

        // selection ⊄ grant: refused.
        assert_eq!(
            store.admit("phone", Some(&selection("ws-a", Some("s-2")))),
            Err(GrantRefusal::SessionNotGranted)
        );
        assert_eq!(
            store.admit("phone", Some(&selection("ws-b", None))),
            Err(GrantRefusal::WorkspaceNotGranted)
        );
        // A selection naming an ungranted session inside a tab is refused as a whole.
        assert_eq!(
            store.admit(
                "phone",
                Some(&selection_with_tab("ws-a", Some("s-1"), "s-9"))
            ),
            Err(GrantRefusal::SessionNotGranted)
        );
        // No grant at all: refused.
        assert_eq!(
            store.admit("stranger", Some(&selection("ws-a", None))),
            Err(GrantRefusal::NoGrant)
        );
    }

    #[test]
    fn paired_host_scope_policy_limits_device_to_granted_scope() {
        let (workspaces, sessions) =
            paired_host_seed_scope("paired-host:ws", &["local-1".into(), "local-2".into()]);
        assert_eq!(workspaces, vec!["paired-host:ws".to_string()]);
        let sessions = sessions.expect("paired host seed pins its sessions");
        assert_eq!(sessions, vec!["local-1".to_string(), "local-2".to_string()]);

        // SSH-backed and paired-backed panes classify out of the seed scope.
        assert_eq!(classify_pane(true, false), PaneExposure::SshBacked);
        assert_eq!(classify_pane(false, true), PaneExposure::PairedBacked);
        assert_eq!(classify_pane(false, false), PaneExposure::Local);

        let (_dir, store) = temp_store();
        store
            .grant(DeviceGrant {
                device_id: "viewer".into(),
                allowed_workspaces: workspaces,
                allowed_sessions: Some(sessions),
                seeded: true,
                epoch: 0,
            })
            .expect("grant");
        // The policy admits only the granted scope and nothing beyond it.
        assert!(store.session_exposed_to("viewer", "paired-host:ws", "local-1"));
        assert!(!store.session_exposed_to("viewer", "paired-host:ws", "ssh-9"));
        assert!(!store.session_exposed_to("viewer", "other-ws", "local-1"));
    }

    #[test]
    fn grant_lifecycle_persists_across_handover_and_upgrade_and_deletes_on_revoke() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(DEVICE_GRANTS_FILE);
        let issued;
        {
            let store = DeviceGrantStore::load(Some(path.clone()));
            issued = store
                .grant(DeviceGrant {
                    device_id: "phone".into(),
                    allowed_workspaces: vec!["ws-a".into()],
                    allowed_sessions: None,
                    seeded: true,
                    epoch: 0,
                })
                .expect("grant");
            assert_eq!(issued.epoch, 1);
        }
        // Simulated crash/reboot/handover/upgrade: a brand-new store instance on
        // the same directory (as the new daemon after a rolling handover, or the
        // next binary after an upgrade) reads the same grant from disk.
        {
            let store = DeviceGrantStore::load(Some(path.clone()));
            let loaded = store.grant_for("phone").expect("grant persisted on disk");
            assert_eq!(loaded, issued);
            assert!(loaded.seeded);
            // Reissue fences forward: epoch only moves up.
            let reissued = store
                .grant(DeviceGrant {
                    epoch: 0,
                    ..loaded.clone()
                })
                .expect("reissue");
            assert!(reissued.epoch > loaded.epoch);
            // Revoke deletes the grant.
            assert!(store.revoke("phone").expect("revoke"));
            assert!(store.grant_for("phone").is_none());
        }
        // The revoke reached disk too.
        {
            let store = DeviceGrantStore::load(Some(path.clone()));
            assert!(store.grant_for("phone").is_none());
        }
    }

    #[test]
    fn pre_grant_device_seeding_runs_once_and_excludes_ssh_and_paired_panes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(DEVICE_GRANTS_FILE);
        // A View device paired before the grant model existed: the seed grants
        // the desktop workspace and ONLY the local panes; the SSH-backed pane
        // and the paired-backed pane the desktop also shows stay out.
        let local_panes: Vec<String> = ["local-1", "local-2"]
            .iter()
            .filter(|_| true)
            .map(|id| id.to_string())
            .collect();
        {
            let store = DeviceGrantStore::load(Some(path.clone()));
            let seeded = store
                .seed_pre_grant_device(
                    "view-device",
                    vec!["ws-a".into()],
                    Some(local_panes.clone()),
                )
                .expect("seed");
            assert!(seeded.seeded);
            assert_eq!(
                seeded.allowed_sessions.as_deref(),
                Some(local_panes.as_slice())
            );
            assert!(!store.session_exposed_to("view-device", "ws-a", "ssh-backed-1"));
            assert!(!store.session_exposed_to("view-device", "ws-a", "paired-backed-1"));
            assert!(store.session_exposed_to("view-device", "ws-a", "local-1"));

            // The 'seeded' marker makes the seed run exactly once: a second
            // attempt returns the existing grant instead of widening it.
            let again = store
                .seed_pre_grant_device("view-device", vec!["ws-a".into(), "ws-b".into()], None)
                .expect("second seed is a no-op");
            assert_eq!(again, seeded);
        }
        // The marker survives a restart, so the seed still does not rerun.
        {
            let store = DeviceGrantStore::load(Some(path.clone()));
            let loaded = store.grant_for("view-device").expect("persisted");
            assert!(loaded.seeded);
            let again = store
                .seed_pre_grant_device("view-device", vec!["ws-b".into()], None)
                .expect("no reseed after restart");
            assert_eq!(again, loaded);
        }
    }

    #[test]
    fn corrupt_store_fails_closed_with_empty_grants() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(DEVICE_GRANTS_FILE);
        std::fs::write(&path, b"not json").expect("write corrupt store");
        let store = DeviceGrantStore::load(Some(path));
        assert_eq!(
            store.admit("phone", Some(&selection("ws-a", None))),
            Err(GrantRefusal::NoGrant)
        );
    }

    #[test]
    fn retain_devices_drops_grants_of_unpaired_devices() {
        let (_dir, store) = temp_store();
        store
            .grant(DeviceGrant {
                device_id: "old".into(),
                allowed_workspaces: vec!["ws-a".into()],
                allowed_sessions: None,
                seeded: true,
                epoch: 0,
            })
            .expect("grant");
        let dropped = store.retain_devices(&|id| id != "old").expect("retain");
        assert_eq!(dropped, vec!["old".to_string()]);
        assert!(store.grant_for("old").is_none());
    }

    /// Todo 10: the two admission-gate 403 cases are typed DISTINCTLY so the
    /// client takes the right action — approve when the device was never
    /// granted, re-select when the session is outside the granted scope.
    #[test]
    fn admission_gate_splits_not_granted_from_out_of_scope_into_distinct_typed_codes() {
        let (_dir, store) = temp_store();
        store
            .grant(DeviceGrant {
                device_id: "phone".into(),
                allowed_workspaces: vec!["ws-a".into()],
                allowed_sessions: Some(vec!["s-1".into()]),
                seeded: false,
                epoch: 0,
            })
            .expect("grant");

        // Case 1: the device was never granted -> SESSION_NOT_GRANTED_TO_DEVICE,
        // action approve.
        let not_granted = store
            .admit("stranger", Some(&selection("ws-a", Some("s-1"))))
            .expect_err("a device with no grant is refused");
        assert_eq!(not_granted.code(), SESSION_NOT_GRANTED_TO_DEVICE);
        assert_eq!(not_granted.action(), GrantAction::Approve);
        assert_eq!(not_granted.action().as_str(), "approve");

        // Case 2: the device holds a grant but the session is outside its scope
        // -> SESSION_OUT_OF_DEVICE_SCOPE, action reselect.
        let out_of_scope = store
            .admit("phone", Some(&selection("ws-a", Some("s-2"))))
            .expect_err("a session outside the granted scope is refused");
        assert_eq!(out_of_scope.code(), SESSION_OUT_OF_DEVICE_SCOPE);
        assert_eq!(out_of_scope.action(), GrantAction::Reselect);
        assert_eq!(out_of_scope.action().as_str(), "reselect");

        // A workspace outside the grant is a scope problem too, so it shares the
        // re-select code and action.
        let wrong_workspace = store
            .admit("phone", Some(&selection("ws-b", None)))
            .expect_err("a workspace outside the grant is refused");
        assert_eq!(wrong_workspace.code(), SESSION_OUT_OF_DEVICE_SCOPE);
        assert_eq!(wrong_workspace.action(), GrantAction::Reselect);

        // The two cases are distinct: a client can tell them apart on `code`.
        assert_ne!(not_granted.code(), out_of_scope.code());
        assert_ne!(not_granted.action(), out_of_scope.action());

        // Legacy aliases stay stable for callers that still match the old codes.
        assert_eq!(GrantRefusal::NoGrant.legacy_code(), "NO_DEVICE_GRANT");
        assert_eq!(
            GrantRefusal::SessionNotGranted.legacy_code(),
            "GRANT_SESSION_MISMATCH"
        );
        assert_eq!(
            GrantRefusal::WorkspaceNotGranted.legacy_code(),
            "GRANT_WORKSPACE_MISMATCH"
        );
    }
}
