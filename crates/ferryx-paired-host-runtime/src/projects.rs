//! Lossless native project projection. No catalog or second inventory authority.
pub use ferryx_daemon_client::paired_host::projects::{Project, Projects};
use ferryx_daemon_client::remote::machine_protocol as m;
use ferryx_foundation::scoped_contracts::RunTarget;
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct StoreFileStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    len: u64,
    mtime: Option<std::time::SystemTime>,
}

impl StoreFileStamp {
    fn of(path: &std::path::Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
            len: meta.len(),
            mtime: meta.modified().ok(),
        })
    }
}

/// Cached last-persisted `(file_stamp, project)` per `(data_dir, workspace_id)` so repeated
/// paired spawns with identical project metadata skip reading, serializing, and fsyncing
/// `paired_projects.json`.
static SAVED_PROJECTS_CACHE: std::sync::LazyLock<
    std::sync::Mutex<
        std::collections::HashMap<(std::path::PathBuf, String), (StoreFileStamp, Project)>,
    >,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

pub fn save_stored_project(data_dir: &std::path::Path, p: Project) -> Result<(), std::io::Error> {
    let _serialized = STORE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = store_path(data_dir);
    let cache_key = (data_dir.to_path_buf(), p.metadata.workspace_id.clone());
    if let Some(current_stamp) = StoreFileStamp::of(&path) {
        let cache = SAVED_PROJECTS_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache
            .get(&cache_key)
            .is_some_and(|(stamp, cached)| *stamp == current_stamp && *cached == p)
        {
            return Ok(());
        }
    }
    let mut map = read_stored_projects(data_dir)?;
    if map.get(&p.metadata.workspace_id) == Some(&p) {
        if let Some(stamp) = StoreFileStamp::of(&path) {
            SAVED_PROJECTS_CACHE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(cache_key, (stamp, p));
        }
        return Ok(());
    }
    map.insert(p.metadata.workspace_id.clone(), p.clone());
    let bytes = serde_json::to_vec_pretty(&map)?;
    std::fs::create_dir_all(data_dir)?;
    // Written beside the store and renamed over it, so a crash mid-write leaves the previous
    // store intact instead of a truncated one.
    let mut staged = tempfile::NamedTempFile::new_in(data_dir)?;
    std::io::Write::write_all(&mut staged, &bytes)?;
    staged.as_file().sync_all()?;
    staged.persist(&path).map_err(|error| error.error)?;
    if let Some(stamp) = StoreFileStamp::of(&path) {
        let mut cache = SAVED_PROJECTS_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.len() >= 256 && !cache.contains_key(&cache_key) {
            cache.clear();
        }
        cache.insert(cache_key, (stamp, p));
    }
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
#[cfg(test)]
#[path = "projects_tests.rs"]
mod tests;
