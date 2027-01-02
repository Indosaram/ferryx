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

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

use crate::remote::auth::write_private_json;
use crate::remote::protocol::RemoteActiveDesktopSelection;

/// File name of the grant store, kept in the canonical remote data directory.
pub const DEVICE_GRANTS_FILE: &str = "remote-device-grants.json";

/// `allowed_workspaces` entry that covers every local pane of this host, current
/// and future. SSH-backed and paired-backed panes stream another machine's
/// bytes, so this entry never covers them: the owner names their workspace or
/// session explicitly.
pub const ALL_LOCAL_WORKSPACES: &str = "*";

/// What a paired device may access. Independent of `DevicePermission` (which
/// decides view vs. input *inside* the granted scope) and of
/// `DeviceAccessScope` (which picks the mirror vs. machine transport).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceGrant {
    pub device_id: String,
    /// Workspaces this device may see, or [`ALL_LOCAL_WORKSPACES`]. A workspace
    /// entry covers the sessions created in it later.
    pub allowed_workspaces: Vec<String>,
    /// `None` means every session inside an allowed workspace is granted; `Some`
    /// pins the workspaces to a subset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_sessions: Option<Vec<String>>,
    /// Sessions granted one by one, whatever their workspace: the ones the
    /// device created itself and the ones the owner approved by id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_sessions: Vec<String>,
    /// True for a grant issued to a device paired before the grant model existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub seeded: bool,
    /// Set by the owner's approve or revoke. A Machine-scope device is restricted only by a
    /// grant carrying it: every other grant leaves that device's host-wide access as it was.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub owner_scoped: bool,
    /// The owner's revocation, kept so it survives a restart and no later write re-grants.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub revoked: bool,
    /// Grant revision: bumped on every `grant` so a holder can fence a stale view
    /// of the grant (same epoch-fencing pattern as the formal kernel
    /// `ferryx_core::protocol_kernels::DeviceGrantKernel`).
    #[serde(default)]
    pub epoch: u64,
}

impl DeviceGrant {
    fn names_session(&self, session_id: &str) -> bool {
        self.extra_sessions.iter().any(|id| id == session_id)
    }

    fn covers_workspace(&self, workspace_id: &str, remote_backed: bool) -> bool {
        self.allowed_workspaces
            .iter()
            .any(|id| id == workspace_id || (!remote_backed && id == ALL_LOCAL_WORKSPACES))
    }

    /// Whether nothing local is held back from the holder.
    pub fn covers_every_local_pane(&self) -> bool {
        self.allowed_sessions.is_none()
            && self
                .allowed_workspaces
                .iter()
                .any(|id| id == ALL_LOCAL_WORKSPACES)
    }

    /// Whether this grant admits `session` inside `workspace`. `remote_backed`
    /// says the session is an SSH-backed or paired-backed pane.
    pub fn admits(
        &self,
        workspace_id: &str,
        session_id: Option<&str>,
        remote_backed: bool,
    ) -> bool {
        if session_id.is_some_and(|session| self.names_session(session)) {
            return true;
        }
        if !self.covers_workspace(workspace_id, remote_backed) {
            return false;
        }
        match (&self.allowed_sessions, session_id) {
            (Some(sessions), Some(session)) => sessions.iter().any(|id| id == session),
            _ => true,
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
    /// granted).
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
            Self::NoGrant => GrantAction::Approve,
            Self::WorkspaceNotGranted | Self::SessionNotGranted => GrantAction::Reselect,
        }
    }
}

impl std::fmt::Display for GrantRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for GrantRefusal {}

/// What an ungranted or out-of-scope device last asked to attach, kept so the
/// owner can see what an approval would answer. Cleared by approve and revoke.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GrantRequest {
    pub workspace_id: Option<String>,
    pub session_id: Option<String>,
}

/// In-memory grant map plus its durable file. All mutations persist before they
/// are visible as committed, so a crash between grant and persist cannot hand
/// out access the disk never recorded; the store always starts from disk.
#[derive(Debug)]
pub struct DeviceGrantStore {
    grants: RwLock<HashMap<String, DeviceGrant>>,
    /// Held across one change and its write to disk, so changes never interleave.
    commit: Mutex<()>,
    requests: RwLock<HashMap<String, GrantRequest>>,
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
            commit: Mutex::new(()),
            requests: RwLock::new(HashMap::new()),
            path,
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The grant a device currently holds, if any.
    pub fn grant_for(&self, device_id: &str) -> Option<DeviceGrant> {
        self.grants
            .read()
            .get(device_id)
            .filter(|grant| !grant.revoked)
            .cloned()
    }

    /// Whether the owner has set this device's scope, by approving or revoking it.
    pub fn is_owner_scoped(&self, device_id: &str) -> bool {
        self.grants
            .read()
            .get(device_id)
            .is_some_and(|grant| grant.owner_scoped)
    }

    pub fn has_owner_scopes(&self) -> bool {
        self.grants.read().values().any(|grant| grant.owner_scoped)
    }

    /// Applies one change, visible only once it is on disk.
    fn change<T>(
        &self,
        apply: impl FnOnce(&mut HashMap<String, DeviceGrant>) -> Result<T, String>,
    ) -> Result<T, String> {
        let _commit = self.commit.lock();
        let mut next = self.grants.read().clone();
        let out = apply(&mut next)?;
        self.persist(&next)?;
        *self.grants.write() = next;
        Ok(out)
    }

    fn insert(
        grants: &mut HashMap<String, DeviceGrant>,
        mut grant: DeviceGrant,
    ) -> Result<DeviceGrant, String> {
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
        Ok(grant)
    }

    /// Issues or replaces a grant, fencing on the grant epoch: a reissue with a
    /// stale epoch is refused so two writers cannot resurrect a revoked scope.
    pub fn grant(&self, grant: DeviceGrant) -> Result<DeviceGrant, String> {
        self.change(|grants| Self::insert(grants, grant))
    }

    /// Withdraws the device's access. `unrestricted` says the device has access without any
    /// grant (Machine scope), so there is something to withdraw even then. Returns whether
    /// access was withdrawn. It takes effect in memory even when the write to disk fails.
    pub fn revoke(&self, device_id: &str, unrestricted: bool) -> Result<bool, String> {
        self.requests.write().remove(device_id);
        let _commit = self.commit.lock();
        let next = {
            let mut grants = self.grants.write();
            let existing = grants.get(device_id);
            let withdraws = existing.map_or(unrestricted, |grant| !grant.revoked);
            if !withdraws {
                return Ok(false);
            }
            let epoch = existing.map_or(0, |grant| grant.epoch).saturating_add(1);
            grants.insert(
                device_id.to_string(),
                DeviceGrant {
                    device_id: device_id.to_string(),
                    owner_scoped: true,
                    revoked: true,
                    epoch,
                    ..DeviceGrant::default()
                },
            );
            grants.clone()
        };
        self.persist(&next)?;
        Ok(true)
    }

    /// Removes the owner's scope of a Machine-scope device, restoring its full access.
    pub fn lift(&self, device_id: &str) -> Result<(), String> {
        self.change(|grants| {
            grants.remove(device_id);
            Ok(())
        })?;
        self.requests.write().remove(device_id);
        Ok(())
    }

    /// Replaces the device's grant with the owner's choice and clears its
    /// pending request. Naming nothing grants every local pane.
    pub fn approve(
        &self,
        device_id: &str,
        mut workspaces: Vec<String>,
        sessions: Vec<String>,
    ) -> Result<DeviceGrant, String> {
        if workspaces.is_empty() && sessions.is_empty() {
            workspaces.push(ALL_LOCAL_WORKSPACES.to_string());
        }
        let grant = self.grant(DeviceGrant {
            device_id: device_id.to_string(),
            allowed_workspaces: workspaces,
            extra_sessions: sessions,
            owner_scoped: true,
            ..DeviceGrant::default()
        })?;
        self.requests.write().remove(device_id);
        Ok(grant)
    }

    /// Grants a session the device created itself.
    pub fn grant_created_session(
        &self,
        device_id: &str,
        workspace_id: &str,
        session_id: &str,
    ) -> Result<(), String> {
        self.change(|grants| {
            let mut grant = grants
                .get(device_id)
                .cloned()
                .unwrap_or_else(|| DeviceGrant {
                    device_id: device_id.to_string(),
                    ..DeviceGrant::default()
                });
            if grant.revoked || grant.admits(workspace_id, Some(session_id), false) {
                return Ok(());
            }
            grant.extra_sessions.push(session_id.to_string());
            grant.epoch = 0;
            Self::insert(grants, grant).map(drop)
        })
    }

    pub fn record_request(&self, device_id: &str, request: GrantRequest) {
        self.requests.write().insert(device_id.to_string(), request);
    }

    pub fn request_for(&self, device_id: &str) -> Option<GrantRequest> {
        self.requests.read().get(device_id).cloned()
    }

    /// Admission gate: refuses when `selection` is not a subset of the device's
    /// grant. A `None` selection (the device views nothing yet) is always
    /// admissible; a device with no grant is refused outright. A tab backed by
    /// another machine is not covered by [`ALL_LOCAL_WORKSPACES`] and is hidden
    /// from the device rather than refusing the local panes beside it.
    pub fn admit(
        &self,
        device_id: &str,
        selection: Option<&RemoteActiveDesktopSelection>,
        remote_backed: &dyn Fn(&str) -> bool,
    ) -> Result<(), GrantRefusal> {
        let Some(selection) = selection else {
            return Ok(());
        };
        let grant = self.grant_for(device_id).ok_or(GrantRefusal::NoGrant)?;
        let workspace = selection.workspace_id.as_deref().unwrap_or_default();
        let session = selection.session_id.as_deref();
        let session_remote = session.is_some_and(remote_backed);
        if !session.is_some_and(|id| grant.names_session(id))
            && (workspace.is_empty() || !grant.covers_workspace(workspace, session_remote))
        {
            return Err(GrantRefusal::WorkspaceNotGranted);
        }
        if !grant.admits(workspace, session, session_remote) {
            return Err(GrantRefusal::SessionNotGranted);
        }
        // Every local tab the selection names must also lie inside the grant: a
        // selection is only admissible as a whole subset, never piecemeal.
        for tab in &selection.terminal_tabs {
            if let Some(id) = tab.session_id.as_deref() {
                let remote = remote_backed(id);
                let hidden = remote && !grant.covers_workspace(workspace, true);
                if !hidden && !grant.admits(workspace, Some(id), remote) {
                    return Err(GrantRefusal::SessionNotGranted);
                }
            }
        }
        Ok(())
    }

    /// Whether a session may be exposed to `device_id` at all (IS-11): a device
    /// never sees a pane outside its grant, whatever the desktop views.
    pub fn session_exposed_to(
        &self,
        device_id: &str,
        workspace_id: &str,
        session_id: &str,
        remote_backed: bool,
    ) -> bool {
        self.grant_for(device_id)
            .is_some_and(|grant| grant.admits(workspace_id, Some(session_id), remote_backed))
    }

    /// One-time migration of devices paired before the grant model existed: they
    /// keep every local pane. The store file is the marker that it ran, so it is
    /// written even with no device, and a later pairing, a revoked grant or an
    /// unreadable file never seeds again.
    pub fn seed_pre_grant(&self, device_ids: &[String]) -> Result<(), String> {
        if self.path.as_deref().is_none_or(Path::exists) {
            return Ok(());
        }
        self.change(|grants| {
            for device_id in device_ids {
                grants.insert(
                    device_id.clone(),
                    DeviceGrant {
                        device_id: device_id.clone(),
                        allowed_workspaces: vec![ALL_LOCAL_WORKSPACES.to_string()],
                        seeded: true,
                        epoch: 1,
                        ..DeviceGrant::default()
                    },
                );
            }
            Ok(())
        })
    }

    /// Drops grants whose device is no longer paired (idle expiry, journal
    /// pruning on the auth side). Returns the dropped device ids.
    pub fn retain_devices(&self, live: &dyn Fn(&str) -> bool) -> Result<Vec<String>, String> {
        if self.grants.read().keys().all(|device_id| live(device_id)) {
            return Ok(Vec::new());
        }
        self.change(|grants| {
            let dropped: Vec<String> = grants
                .keys()
                .filter(|device_id| !live(device_id))
                .cloned()
                .collect();
            grants.retain(|device_id, _| live(device_id));
            Ok(dropped)
        })
    }

    fn persist(&self, grants: &HashMap<String, DeviceGrant>) -> Result<(), String> {
        let Some(path) = self.path.as_deref() else {
            return Ok(());
        };
        let snapshot = PersistedDeviceGrants {
            grants: grants.values().cloned().collect(),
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

    fn local_only(_: &str) -> bool {
        false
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
                extra_sessions: Vec::new(),
                epoch: 0,
                ..DeviceGrant::default()
            })
            .expect("grant");

        // Subset: admitted.
        assert!(store
            .admit("phone", Some(&selection("ws-a", Some("s-1"))), &local_only)
            .is_ok());
        assert!(store
            .admit("phone", Some(&selection("ws-a", None)), &local_only)
            .is_ok());
        assert!(store.admit("phone", None, &local_only).is_ok());

        // selection ⊄ grant: refused.
        assert_eq!(
            store.admit("phone", Some(&selection("ws-a", Some("s-2"))), &local_only),
            Err(GrantRefusal::SessionNotGranted)
        );
        assert_eq!(
            store.admit("phone", Some(&selection("ws-b", None)), &local_only),
            Err(GrantRefusal::WorkspaceNotGranted)
        );
        // A selection naming an ungranted session inside a tab is refused as a whole.
        assert_eq!(
            store.admit(
                "phone",
                Some(&selection_with_tab("ws-a", Some("s-1"), "s-9")),
                &local_only
            ),
            Err(GrantRefusal::SessionNotGranted)
        );
        // No grant at all: refused.
        assert_eq!(
            store.admit("stranger", Some(&selection("ws-a", None)), &local_only),
            Err(GrantRefusal::NoGrant)
        );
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
                    extra_sessions: Vec::new(),
                    seeded: true,
                    epoch: 0,
                    ..DeviceGrant::default()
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
            assert!(store.revoke("phone", false).expect("revoke"));
            assert!(store.grant_for("phone").is_none());
        }
        // The revoke reached disk too.
        {
            let store = DeviceGrantStore::load(Some(path.clone()));
            assert!(store.grant_for("phone").is_none());
        }
    }

    #[test]
    fn pre_grant_seed_runs_once_and_covers_future_local_sessions_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(DEVICE_GRANTS_FILE);
        {
            let store = DeviceGrantStore::load(Some(path.clone()));
            store.seed_pre_grant(&["old".to_string()]).expect("seed");
            assert!(store.session_exposed_to("old", "any-ws", "later-session", false));
            assert!(!store.session_exposed_to("old", "any-ws", "ssh-pane", true));
            assert!(store.revoke("old", false).expect("revoke"));
        }
        // A restart neither restores a revoked grant nor seeds a new pairing.
        let store = DeviceGrantStore::load(Some(path));
        store
            .seed_pre_grant(&["old".to_string(), "new".to_string()])
            .expect("no reseed");
        assert!(store.grant_for("old").is_none() && store.grant_for("new").is_none());
    }

    #[test]
    fn approve_request_and_created_session_grants() {
        let (_dir, store) = temp_store();
        let wanted = selection("ws-a", Some("s-1"));
        assert_eq!(
            store.admit("phone", Some(&wanted), &local_only),
            Err(GrantRefusal::NoGrant)
        );
        store.record_request("phone", GrantRequest::default());

        store
            .approve("phone", Vec::new(), Vec::new())
            .expect("approve");
        assert!(store.request_for("phone").is_none());
        assert!(store.admit("phone", Some(&wanted), &local_only).is_ok());
        // Another machine's pane beside a local one is hidden, not a refusal.
        let mixed = selection_with_tab("ws-a", Some("s-1"), "ssh-pane");
        let ssh = |id: &str| id == "ssh-pane";
        assert!(store.admit("phone", Some(&mixed), &ssh).is_ok());
        assert_eq!(
            store.admit("phone", Some(&selection("ws-a", Some("ssh-pane"))), &ssh),
            Err(GrantRefusal::WorkspaceNotGranted)
        );

        // Naming a scope replaces the grant; a named workspace covers its later
        // sessions and a named session covers only itself.
        store
            .approve("phone", vec!["ws-b".into()], vec!["s-1".into()])
            .expect("narrow");
        assert!(store.session_exposed_to("phone", "ws-b", "later", false));
        assert!(store.session_exposed_to("phone", "ws-a", "s-1", false));
        assert!(!store.session_exposed_to("phone", "ws-a", "s-2", false));

        store
            .grant_created_session("phone", "ws-a", "made")
            .expect("auto grant");
        assert!(store.session_exposed_to("phone", "ws-a", "made", false));
        assert!(!store.session_exposed_to("phone", "ws-a", "s-2", false));
    }

    #[test]
    fn corrupt_store_fails_closed_with_empty_grants() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(DEVICE_GRANTS_FILE);
        std::fs::write(&path, b"not json").expect("write corrupt store");
        let store = DeviceGrantStore::load(Some(path));
        assert_eq!(
            store.admit("phone", Some(&selection("ws-a", None)), &local_only),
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
                extra_sessions: Vec::new(),
                seeded: true,
                epoch: 0,
                ..DeviceGrant::default()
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
                extra_sessions: Vec::new(),
                epoch: 0,
                ..DeviceGrant::default()
            })
            .expect("grant");

        // Case 1: the device was never granted -> SESSION_NOT_GRANTED_TO_DEVICE,
        // action approve.
        let not_granted = store
            .admit(
                "stranger",
                Some(&selection("ws-a", Some("s-1"))),
                &local_only,
            )
            .expect_err("a device with no grant is refused");
        assert_eq!(not_granted.code(), SESSION_NOT_GRANTED_TO_DEVICE);
        assert_eq!(not_granted.action(), GrantAction::Approve);
        assert_eq!(not_granted.action().as_str(), "approve");

        // Case 2: the device holds a grant but the session is outside its scope
        // -> SESSION_OUT_OF_DEVICE_SCOPE, action reselect.
        let out_of_scope = store
            .admit("phone", Some(&selection("ws-a", Some("s-2"))), &local_only)
            .expect_err("a session outside the granted scope is refused");
        assert_eq!(out_of_scope.code(), SESSION_OUT_OF_DEVICE_SCOPE);
        assert_eq!(out_of_scope.action(), GrantAction::Reselect);
        assert_eq!(out_of_scope.action().as_str(), "reselect");

        // A workspace outside the grant is a scope problem too, so it shares the
        // re-select code and action.
        let wrong_workspace = store
            .admit("phone", Some(&selection("ws-b", None)), &local_only)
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
