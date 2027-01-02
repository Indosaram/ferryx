//! Private durable registration state, independent of GUI and SSH snapshots.
use crate::{remote::machine_protocol::Availability, scoped_contracts::Epoch};
pub use ferryx_daemon_client::remote::workspace_catalog::{CatalogProject, DesktopLocalProject};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CatalogRow {
    pub repo_root: PathBuf,
    pub mirror_exposed: bool,
    pub availability: Availability,
    /// Daemon-internal supervisor workspace (e.g. `<state_dir>/role-panes` or hub worker trees).
    /// Resolves root jail for hub spawns, but never appears in user project listings or events.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub internal: bool,
}

/// Parses a persisted `worktree_observations` entry.
/// - Encoded format: `"<u64>:<digest>"` -> `(Some(Epoch(rev)), digest)`
/// - Legacy format (v1 / older v2): `"<digest>"` -> `(None, digest)`
pub fn parse_worktree_observation(raw: &str) -> (Option<Epoch>, &str) {
    if let Some((rev_str, digest)) = raw.split_once(':') {
        if !rev_str.is_empty() && rev_str.bytes().all(|b| b.is_ascii_digit()) && !digest.is_empty()
        {
            if let Ok(rev) = rev_str.parse::<u64>() {
                return (Some(Epoch(rev)), digest);
            }
        }
    }
    (None, raw)
}

pub fn encode_worktree_observation(revision: Epoch, digest: &str) -> String {
    format!("{}:{digest}", revision.0)
}

impl Catalog {
    pub fn projects(&self) -> Vec<CatalogProject> {
        self.workspaces
            .iter()
            .filter(|(workspace_id, row)| {
                !row.internal && !crate::worktree::is_internal_workspace_id(workspace_id)
            })
            .map(|(workspace_id, row)| CatalogProject {
                workspace_id: workspace_id.clone(),
                repo_root: row.repo_root.clone(),
            })
            .collect()
    }

    /// Returns the workspace's persisted worktree revision, falling back to
    /// `self.revision` for legacy bare-digest entries.
    pub fn worktree_revision(&self, workspace: &str) -> Option<Epoch> {
        self.worktree_observations
            .get(workspace)
            .map(|raw| parse_worktree_observation(raw).0.unwrap_or(self.revision))
    }

    /// Pins legacy bare-digest entries in memory to the loaded `self.revision` so
    /// unchanged reads need no disk I/O and unrelated catalog bumps cannot shift
    /// legacy workspaces before their first read.
    pub fn pin_legacy_worktree_observations(&mut self) {
        let baseline = self.revision;
        for raw in self.worktree_observations.values_mut() {
            if parse_worktree_observation(raw).0.is_none() {
                *raw = encode_worktree_observation(baseline, raw);
            }
        }
    }

    /// Computes the next strictly-monotonic per-workspace worktree revision after
    /// an explicit worktree mutation has already incremented `self.revision`.
    pub fn next_worktree_revision_after_mutation(&self, workspace: &str) -> Result<Epoch, String> {
        // Inspect only an explicitly persisted per-workspace revision: a legacy bare-digest
        // entry had baseline `self.revision - 1` before this mutation incremented `self.revision`,
        // so `self.revision` is already strictly greater without double-bumping.
        let explicit_prev = self
            .worktree_observations
            .get(workspace)
            .and_then(|raw| parse_worktree_observation(raw).0);
        match explicit_prev {
            Some(prev) if prev.0 >= self.revision.0 => prev
                .0
                .checked_add(1)
                .map(Epoch)
                .ok_or_else(|| "CAPACITY_EXCEEDED".into()),
            _ => Ok(self.revision),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Ownership {
    pub desktop: bool,
    pub machine: bool,
    pub legacy: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Catalog {
    pub version: u32,
    pub revision: Epoch,
    pub workspaces: BTreeMap<String, CatalogRow>,
    pub desktop_local_projects: Option<Vec<DesktopLocalProject>>,
    pub ownership: BTreeMap<String, Ownership>,
    /// Last observed Git state, committed with the revision that fences deletion.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub worktree_observations: BTreeMap<String, String>,
    /// Atomic proof of the most recent catalog transaction, not a second journal.
    /// The next commit is admitted only after this receipt reaches the journal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transaction: Option<super::machine_operation_journal::Record>,
}

impl Default for Catalog {
    fn default() -> Self {
        Self {
            version: 2,
            revision: Epoch(0),
            workspaces: BTreeMap::new(),
            desktop_local_projects: None,
            ownership: BTreeMap::new(),
            worktree_observations: BTreeMap::new(),
            transaction: None,
        }
    }
}

/// Decode each supported envelope explicitly. V1 rows have unknown provenance,
/// not inferred desktop ownership, and retain every journal/observation field.
fn decode(bytes: &[u8]) -> Result<Catalog, String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct V1 {
        version: u32,
        revision: Epoch,
        workspaces: BTreeMap<String, CatalogRow>,
        #[serde(default)]
        worktree_observations: BTreeMap<String, String>,
        #[serde(default)]
        transaction: Option<super::machine_operation_journal::Record>,
    }
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    match value.get("version").and_then(serde_json::Value::as_u64) {
        Some(1) => {
            let old: V1 = serde_json::from_value(value).map_err(|e| e.to_string())?;
            debug_assert_eq!(old.version, 1);
            let ownership = old
                .workspaces
                .keys()
                .map(|id| {
                    (
                        id.clone(),
                        Ownership {
                            legacy: true,
                            ..Ownership::default()
                        },
                    )
                })
                .collect();
            Ok(Catalog {
                version: 2,
                revision: old.revision,
                workspaces: old.workspaces,
                worktree_observations: old.worktree_observations,
                transaction: old.transaction,
                desktop_local_projects: None,
                ownership,
            })
        }
        Some(2) => serde_json::from_value(value).map_err(|e| e.to_string()),
        _ => Err("Unsupported catalog version".into()),
    }
}

pub fn load(path: &Path) -> Result<Catalog, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Catalog::default()),
        Err(e) => return Err(e.to_string()),
    };
    let parsed = decode(&bytes).and_then(|catalog| {
        for (id, row) in &catalog.workspaces {
            crate::worktree::WorkspaceRegistry::validate_workspace_id(id)
                .map_err(|e| e.to_string())?;
            if !row.repo_root.is_absolute() || row.repo_root.parent().is_none() {
                return Err("Invalid catalog root".into());
            }
        }
        if let Some(projects) = &catalog.desktop_local_projects {
            let mut ids = std::collections::BTreeSet::new();
            for project in projects {
                crate::worktree::WorkspaceRegistry::validate_workspace_id(&project.workspace_id)
                    .map_err(|e| e.to_string())?;
                if !ids.insert(&project.workspace_id)
                    || !project.repo_root.is_absolute()
                    || project.repo_root.parent().is_none()
                {
                    return Err("Invalid desktop membership".into());
                }
            }
        }
        Ok(catalog)
    });
    if parsed.is_err() {
        // Preserve the original as a persistent fail-closed marker, and keep a
        // diagnostic copy. A restart must not turn quarantine into an empty store.
        let quarantine = path.with_extension(format!("quarantine.{}", uuid::Uuid::new_v4()));
        super::auth::write_private_json(&quarantine, &serde_json::json!({"originalBytes": bytes}))
            .map_err(|e| format!("Catalog quarantine failed: {e}"))?;
    }
    parsed
}

pub fn persist(path: &Path, catalog: &Catalog) -> Result<(), String> {
    super::auth::write_private_json(path, catalog).map_err(|e| e.to_string())?;
    #[cfg(any(test, feature = "test-support"))]
    if FAIL_DIRECTORY_SYNC.with(|fail| fail.replace(false)) {
        return Err("Injected post-rename directory sync failure".into());
    }
    // The shared writer tolerates directory-sync failures for legacy stores.
    // Catalog admission must not: an ambiguous commit fences further mutations.
    #[cfg(unix)]
    std::fs::File::open(path.parent().ok_or("Catalog has no parent")?)
        .and_then(|directory| directory.sync_all())
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    pub static FAIL_DIRECTORY_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn v1_migration_retains_legacy_rows_observations_and_empty_authority_distinction() {
        ferryx_foundation::blocking::run_blocking(|| {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("catalog");
            let missing = root.path().join("missing-volume/repo");
            let user_temp = root.path().join("user-temp");
            let home = root.path().join("home");
            std::fs::create_dir(&user_temp).unwrap();
            std::fs::create_dir(&home).unwrap();
            let user_temp = std::fs::canonicalize(user_temp).unwrap();
            let old = serde_json::json!({"version":1,"revision":"7","workspaces":{
                "external":{"repoRoot":missing,"mirrorExposed":true,"availability":"missing"},
                "user-temp":{"repoRoot":user_temp,"mirrorExposed":true,"availability":"ready"},
                "leaked-temp":{"repoRoot":root.path().join("gone"),"mirrorExposed":false,"availability":"missing"},
                "machine":{"repoRoot":root.path().join("machine"),"mirrorExposed":false,"availability":"missing"},
                "home":{"repoRoot":home,"mirrorExposed":true,"availability":"ready"}
            },"worktreeObservations":{"external":"digest"}});
            super::super::auth::write_private_json(&path, &old).unwrap();
            let migrated = super::load(&path).unwrap();
            assert_eq!(migrated.version, 2);
            assert_eq!(migrated.revision.0, 7);
            assert_eq!(migrated.workspaces["external"].repo_root, missing);
            assert_eq!(migrated.worktree_observations["external"], "digest");
            assert!(migrated.ownership["external"].legacy);
            assert!(migrated.desktop_local_projects.is_none());
            assert_eq!(migrated.workspaces.len(), 5);
            super::persist(&path, &migrated).unwrap();
            assert_eq!(super::load(&path).unwrap().version, 2);
            let service = crate::daemon::workspace_service::DaemonWorkspaceService::new(crate::worktree::WorkspaceRegistry::new(), path);
            service.sync_desktop_local_projects(vec![
                super::DesktopLocalProject { workspace_id: "external".into(), repo_root: missing },
                super::DesktopLocalProject { workspace_id: "user-temp".into(), repo_root: user_temp.clone() },
            ]).unwrap();
            let synced = service.catalog().unwrap();
            assert_eq!(synced.workspaces.len(), 5);
            assert!(synced.ownership.values().all(|owner| owner.legacy));
            assert_eq!(synced.desktop_local_projects.unwrap().len(), 2);
            assert!(user_temp.is_dir() && home.is_dir());
            drop(service);
            root.close().unwrap();
            Ok(())
        }).await.unwrap();
    }

    #[test]
    fn worktree_observation_encoding_roundtrips_and_parses_legacy_bare_digests() {
        use crate::scoped_contracts::Epoch;

        assert_eq!(
            super::parse_worktree_observation("digest"),
            (None, "digest")
        );
        assert_eq!(
            super::parse_worktree_observation("deadbeef0123"),
            (None, "deadbeef0123")
        );
        assert_eq!(
            super::parse_worktree_observation("+42:deadbeef"),
            (None, "+42:deadbeef")
        );
        assert_eq!(super::parse_worktree_observation("42:"), (None, "42:"));
        let encoded = super::encode_worktree_observation(Epoch(42), "deadbeef0123");
        assert_eq!(encoded, "42:deadbeef0123");
        assert_eq!(
            super::parse_worktree_observation(&encoded),
            (Some(Epoch(42)), "deadbeef0123")
        );

        let mut catalog = super::Catalog::default();
        catalog.revision = Epoch(5);
        catalog
            .worktree_observations
            .insert("legacy".into(), "abcdef".into());
        catalog.worktree_observations.insert(
            "modern".into(),
            super::encode_worktree_observation(Epoch(10), "abcdef"),
        );
        assert_eq!(catalog.worktree_revision("missing"), None);
        assert_eq!(catalog.worktree_revision("legacy"), Some(Epoch(5)));
        assert_eq!(catalog.worktree_revision("modern"), Some(Epoch(10)));

        catalog.revision = Epoch(6);
        assert_eq!(
            catalog
                .next_worktree_revision_after_mutation("missing")
                .unwrap(),
            Epoch(6)
        );
        assert_eq!(
            catalog
                .next_worktree_revision_after_mutation("legacy")
                .unwrap(),
            Epoch(6)
        );
        assert_eq!(
            catalog
                .next_worktree_revision_after_mutation("modern")
                .unwrap(),
            Epoch(11)
        );

        catalog.worktree_observations.insert(
            "maxed".into(),
            super::encode_worktree_observation(Epoch(u64::MAX), "abcdef"),
        );
        assert_eq!(
            catalog.next_worktree_revision_after_mutation("maxed"),
            Err("CAPACITY_EXCEEDED".into())
        );

        catalog.revision = Epoch(7);
        catalog.pin_legacy_worktree_observations();
        assert_eq!(catalog.worktree_observations["legacy"], "7:abcdef");
        assert_eq!(catalog.worktree_observations["modern"], "10:abcdef");
    }
}
