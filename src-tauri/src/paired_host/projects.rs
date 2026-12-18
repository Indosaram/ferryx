//! Lossless native project projection. No catalog or second inventory authority.
use crate::{remote::machine_protocol as m, scoped_contracts::RunTarget};
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    #[serde(flatten)]
    pub metadata: m::Project,
    pub remote_workspace_id: String,
    pub target: RunTarget,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Projects {
    pub revision: crate::scoped_contracts::Epoch,
    pub completeness: m::Completeness,
    pub projects: Vec<Project>,
    pub unavailable_workspace_ids: Vec<String>,
}
pub fn project(host: &str, mut metadata: m::Project) -> Project {
    let remote_workspace_id = metadata.workspace_id.clone();
    metadata.workspace_id = id(host, &remote_workspace_id);
    Project {
        metadata,
        remote_workspace_id,
        target: RunTarget::PairedDaemon {
            host_id: host.into(),
        },
    }
}
pub fn id(host: &str, remote: &str) -> String {
    m::desktop_workspace_id(host, remote).expect("string identity tuple")
}
pub fn projects(host: &str, rows: m::Projects) -> Projects {
    Projects {
        revision: rows.revision,
        completeness: rows.completeness,
        projects: rows
            .projects
            .into_iter()
            .map(|p| project(host, p))
            .collect(),
        unavailable_workspace_ids: rows
            .unavailable_workspace_ids
            .iter()
            .map(|p| id(host, p))
            .collect(),
    }
}

/// Recover only a uniquely registered path from a complete inventory of the same host.
pub fn recover_remote_id<'a>(
    rows: &'a Projects,
    host: &str,
    remote_id: &str,
    repo_root: &str,
) -> Option<&'a str> {
    if rows.completeness != m::Completeness::Complete || repo_root.is_empty() {
        return None;
    }
    let same_host = |p: &&Project| {
        matches!(&p.target,
        RunTarget::PairedDaemon { host_id } if host_id == host)
    };
    if rows
        .projects
        .iter()
        .filter(same_host)
        .any(|p| p.remote_workspace_id == remote_id)
    {
        return None;
    }
    let mut matches = rows.projects.iter().filter(same_host).filter(|p| {
        p.metadata.repo_root == repo_root
            && p.metadata.availability == m::Availability::Ready
            && !rows
                .unavailable_workspace_ids
                .contains(&p.metadata.workspace_id)
    });
    let found = matches.next()?;
    matches
        .next()
        .is_none()
        .then_some(found.remote_workspace_id.as_str())
}

pub fn store_path(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join("paired_projects.json")
}

/// Serializes every read-modify-write of the store in this process, so two concurrent saves
/// cannot each read the old map and drop the other's entry.
static STORE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The stored projects, empty when the store does not exist yet.
///
/// An unreadable or unparsable store is an error, not an empty map: a save built on an empty
/// map would replace every project registered before.
pub fn read_stored_projects(
    data_dir: &std::path::Path,
) -> Result<std::collections::BTreeMap<String, Project>, std::io::Error> {
    match std::fs::read(store_path(data_dir)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::from),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(std::collections::BTreeMap::new())
        }
        Err(error) => Err(error),
    }
}

pub fn save_stored_project(data_dir: &std::path::Path, p: Project) -> Result<(), std::io::Error> {
    let _serialized = STORE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut map = read_stored_projects(data_dir)?;
    map.insert(p.metadata.workspace_id.clone(), p);
    let bytes = serde_json::to_vec_pretty(&map)?;
    std::fs::create_dir_all(data_dir)?;
    // Written beside the store and renamed over it, so a crash mid-write leaves the previous
    // store intact instead of a truncated one.
    let mut staged = tempfile::NamedTempFile::new_in(data_dir)?;
    std::io::Write::write_all(&mut staged, &bytes)?;
    staged.as_file().sync_all()?;
    staged
        .persist(store_path(data_dir))
        .map_err(|error| error.error)?;
    Ok(())
}

pub fn resolve_stored_project(data_dir: &std::path::Path, workspace_id: &str) -> Option<Project> {
    match read_stored_projects(data_dir) {
        Ok(map) => map.get(workspace_id).cloned(),
        Err(error) => {
            tracing::warn!(%error, "paired project store is unreadable; treating it as empty");
            None
        }
    }
}
#[cfg(all(test, feature = "desktop"))]
#[path = "projects_tests.rs"]
mod tests;
