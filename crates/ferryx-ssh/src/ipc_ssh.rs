//! Pure SSH store CRUD, SSH config parse/import, connection test summaries,
//! credential transaction locks, and SSH host/worktree orchestration helpers
//! (Tauri-free core of `ipc::ssh`).

use crate::config::{import_aliases, parse_ssh_config};
use crate::operations::RemoteRemovalReport;
use crate::password::{self, Password};
use crate::runtime::RemoteEnvironment;
use crate::{operations, projects, resources, runtime, worktree, SshHost, SshHostSource};
use ferryx_daemon_client::daemon::client::{DaemonClient, DaemonLifecycle};
use ferryx_daemon_client::daemon::protocol::{DaemonRequest, DaemonResponse};
use ferryx_daemon_client::daemon::resource_usage::{HostResourceSnapshot, ProcessListSnapshot};
pub use ferryx_daemon_client::remote::machine_protocol::Platform;
pub use ferryx_daemon_client::ssh::{deserialize_resilient_hosts, SshHostStore};
use ferryx_foundation::blocking::run_blocking;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_worktree::BranchDeletionPreview;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};

/// Serializes every read-modify-write of the SSH host store.
///
/// Each mutating command runs its load/modify/save on its own `run_blocking`
/// thread, so two concurrent commands would otherwise both read the same
/// snapshot and the second `save_store` would silently discard the first
/// command's change. The store is a single process-wide file, so one global
/// lock is the whole fix.
static SSH_STORE_LOCK: Mutex<()> = Mutex::new(());

// Credential mutations and probes must not race a replacement password for the
// same host in the other process. Keying per canonical host endpoint ensures a
// slow probe on Host A never blocks testing or editing credentials on Host B,
// while expired `Weak` entries are pruned so the map cannot grow unbounded.
static SSH_CREDENTIAL_TRANSACTIONS: OnceLock<Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> =
    OnceLock::new();

pub fn ssh_credential_transaction_key(host: &SshHost) -> String {
    let jump = host
        .jump_host
        .as_deref()
        .unwrap_or("")
        .trim()
        .split(',')
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(",");
    format!("{}|{}", host.key(), jump)
}

pub fn ssh_credential_transaction_lock(host: &SshHost) -> Arc<tokio::sync::Mutex<()>> {
    let key = ssh_credential_transaction_key(host);
    let map = SSH_CREDENTIAL_TRANSACTIONS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|_, weak| weak.strong_count() > 0);
    if let Some(existing) = guard.get(&key).and_then(Weak::upgrade) {
        return existing;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    guard.insert(key, Arc::downgrade(&lock));
    lock
}

pub async fn lock_ssh_credential_transaction(host: &SshHost) -> tokio::sync::OwnedMutexGuard<()> {
    ssh_credential_transaction_lock(host).lock_owned().await
}

/// Acquires the store lock, recovering from a poisoned mutex.
///
/// A panic in one command must not permanently disable SSH host editing: the
/// guarded data lives on disk, not in the mutex, so the poison flag carries no
/// corrupted in-memory state to protect.
pub fn lock_ssh_store() -> MutexGuard<'static, ()> {
    SSH_STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshTargetSummary {
    pub host: SshHost,
    pub reachable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub environment: Option<RemoteEnvironment>,
    /// Whether a discovered target is set up (runs an attach-capable Ferryx daemon). The wire
    /// name predates the daemon route and stays for the UI.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub helper: Option<TargetSetupState>,
    pub diagnostic: Option<IpcError>,
    pub checked_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TargetSetupState {
    Installed,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshTailscaleSyncResult {
    pub hosts: Vec<SshHost>,
    pub targets: Vec<SshTargetSummary>,
    pub discovery_error: Option<IpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemSshConfigResult {
    pub path: String,
    pub exists: bool,
    pub raw_text: String,
    pub hosts: Vec<SshHost>,
}

/// The "Installing Ferryx" state of the SSH host behind a workspace: `phase` is `installing`
/// or `starting` while the daemon installs Ferryx there for a pane it is opening.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelperUpdateState {
    pub host_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SshClipboardImagePaste {
    pub remote_path: String,
    pub byte_length: usize,
}

/// Resolves the `ssh_hosts.json` path from `FERRYX_DATA_DIR` or `app_data_dir` + `is_dev_runtime`.
pub fn ssh_store_path_for(app_data_dir: &Path, is_dev_runtime: bool) -> PathBuf {
    if let Some(dir) = std::env::var_os("FERRYX_DATA_DIR") {
        return PathBuf::from(dir).join("ssh_hosts.json");
    }
    if is_dev_runtime {
        app_data_dir.join("dev").join("ssh_hosts.json")
    } else {
        app_data_dir.join("ssh_hosts.json")
    }
}

pub fn expand_tilde_path(raw: &str, home: Option<&Path>) -> PathBuf {
    if raw == "~" {
        home.map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(raw))
    } else if let Some(stripped) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        match home {
            Some(h) => {
                let mut path = h.to_path_buf();
                for component in stripped.split(['/', '\\']) {
                    if !component.is_empty() {
                        path.push(component);
                    }
                }
                path
            }
            None => PathBuf::from(raw),
        }
    } else {
        PathBuf::from(raw)
    }
}

pub fn read_ssh_config_file(path: &Path) -> Result<SystemSshConfigResult, IpcError> {
    let path_str = path.to_string_lossy().into_owned();
    if !path.is_file() {
        return Ok(SystemSshConfigResult {
            path: path_str,
            exists: false,
            raw_text: String::new(),
            hosts: Vec::new(),
        });
    }

    let raw_text = std::fs::read_to_string(path).map_err(|e| {
        IpcError::new(
            IpcErrorCode::IoError,
            format!("Failed to read SSH config at {}: {}", path_str, e),
        )
    })?;
    let parsed = parse_ssh_config(&raw_text);
    let hosts = import_aliases(&parsed, &[]);

    Ok(SystemSshConfigResult {
        path: path_str,
        exists: true,
        raw_text,
        hosts,
    })
}

/// The aliases currently declared in the user's `~/.ssh/config`.
///
/// `None` means the file could not be read at all, which is not the same as "the user has no
/// aliases": pruning config rows against an unreadable file would erase every imported alias.
pub fn system_ssh_config_for_sync() -> Option<Vec<SshHost>> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let text = std::fs::read_to_string(PathBuf::from(home).join(".ssh/config")).ok()?;
    Some(import_aliases(&parse_ssh_config(&text), &[]))
}

pub fn load_store(path: &Path) -> Result<SshHostStore, IpcError> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
            IpcError::new(
                IpcErrorCode::ParseError,
                format!("Failed to parse ssh store: {}", e),
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(SshHostStore::default()),
        Err(e) => Err(IpcError::new(
            IpcErrorCode::IoError,
            format!("Failed to read ssh store: {}", e),
        )),
    }
}

pub fn save_store(path: &Path, store: &SshHostStore) -> Result<(), IpcError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!("Failed to create ssh store dir: {}", e),
            )
        })?;
    }
    let serialized = serde_json::to_string_pretty(store)
        .map_err(|e| IpcError::internal(format!("Failed to serialize ssh store: {}", e)))?;
    // A per-write unique temp name: two concurrent writers sharing one fixed
    // `.json.tmp` would interleave their bytes and rename a corrupt blend into
    // place. The lock above already serializes in-process callers; this keeps a
    // second process (CLI, a stale instance) from colliding too.
    let tmp = path.with_extension(format!(
        "json.tmp.{}.{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let write_result =
        std::fs::write(&tmp, serialized.as_bytes()).and_then(|()| std::fs::rename(&tmp, path));
    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_result.map_err(|e| {
        IpcError::new(
            IpcErrorCode::IoError,
            format!("Failed to write ssh store: {}", e),
        )
    })?;
    projects::invalidate_store_memo(path);
    Ok(())
}

pub fn same_ssh_endpoint(a: &SshHost, b: &SshHost) -> bool {
    (&a.hostname, &a.username, a.port, &a.jump_host)
        == (&b.hostname, &b.username, b.port, &b.jump_host)
}

/// Fence OS results against concurrent deletion or routing changes.
pub fn persist_discovered_ssh_os(
    store_path: &Path,
    probed_host: &SshHost,
    discovered_os: Option<Platform>,
) -> Result<Option<SshHost>, IpcError> {
    let _guard = lock_ssh_store();
    let mut store = load_store(store_path)?;
    let Some(stored) = store
        .hosts
        .iter_mut()
        .find(|host| host.id == probed_host.id)
    else {
        return Ok(None);
    };
    if !same_ssh_endpoint(stored, probed_host) {
        return Ok(None);
    }
    let changed = discovered_os.is_some() && stored.os != discovered_os;
    if changed {
        stored.os = discovered_os;
    }
    let updated = stored.clone();
    if changed {
        save_store(store_path, &store)?;
    }
    Ok(Some(updated))
}

/// Fence a batch of discovered OS results against concurrent deletion or routing changes in a
/// single lock + load + atomic save pass.
///
/// Returns `(current_hosts, updates)` where `updates` aligns 1:1 with `entries` and holds
/// `Some(updated_host)` for each entry whose host still exists with the same endpoint, or `None`
/// if it was concurrently deleted or re-routed.
pub fn persist_discovered_ssh_os_batch(
    store_path: &Path,
    entries: &[(SshHost, Option<Platform>)],
) -> Result<(Vec<SshHost>, Vec<Option<SshHost>>), IpcError> {
    let _guard = lock_ssh_store();
    let mut store = load_store(store_path)?;
    let index_by_id: std::collections::HashMap<String, usize> = store
        .hosts
        .iter()
        .enumerate()
        .map(|(idx, host)| (host.id.clone(), idx))
        .collect();
    let mut any_changed = false;
    for (probed_host, discovered_os) in entries {
        let Some(&idx) = index_by_id.get(probed_host.id.as_str()) else {
            continue;
        };
        let stored = &mut store.hosts[idx];
        if !same_ssh_endpoint(stored, probed_host) {
            continue;
        }
        if discovered_os.is_some() && stored.os != *discovered_os {
            stored.os = *discovered_os;
            any_changed = true;
        }
    }
    if any_changed {
        save_store(store_path, &store)?;
    }
    let updated = entries
        .iter()
        .map(|(probed_host, _)| {
            let &idx = index_by_id.get(probed_host.id.as_str())?;
            let stored = &store.hosts[idx];
            same_ssh_endpoint(stored, probed_host).then(|| stored.clone())
        })
        .collect();
    Ok((store.hosts, updated))
}

pub fn update_host_in_store(path: &Path, mut host: SshHost) -> Result<Vec<SshHost>, IpcError> {
    let _guard = lock_ssh_store();
    let mut store = load_store(path)?;
    if let Some(slot) = store
        .hosts
        .iter_mut()
        .find(|existing| existing.id == host.id)
    {
        if !same_ssh_endpoint(slot, &host) {
            host.os = None;
        } else if host.os.is_none() {
            host.os = slot.os;
        }
        *slot = host;
    } else {
        store.hosts.push(host);
    }
    save_store(path, &store)?;
    Ok(store.hosts)
}

pub fn import_config_into_store(path: &Path, config_text: &str) -> Result<Vec<SshHost>, IpcError> {
    let _guard = lock_ssh_store();
    let mut store = load_store(path)?;
    let parsed = parse_ssh_config(config_text);
    let already_stored: Vec<String> = store.hosts.iter().map(|host| host.key()).collect();
    let imported = import_aliases(&parsed, &already_stored);
    for host in imported {
        let key = host.key();
        store.tombstones.retain(|tombstone| tombstone != &key);
        if let Some(position) = store
            .hosts
            .iter()
            .position(|existing| existing.id == host.id)
        {
            store.hosts[position] = host;
        } else {
            store.hosts.push(host);
        }
    }
    save_store(path, &store)?;
    Ok(store.hosts)
}

pub fn delete_host_in_store(path: &Path, id: &str) -> Result<Vec<SshHost>, IpcError> {
    let _guard = lock_ssh_store();
    let mut store = load_store(path)?;
    if let Some(position) = store.hosts.iter().position(|host| host.id == id) {
        let removed = store.hosts.remove(position);
        let discovery_key = format!("tailscale-host:{}", removed.hostname.to_ascii_lowercase());
        if !store.tombstones.contains(&discovery_key) {
            store.tombstones.push(discovery_key);
        }
        if removed.id.starts_with("tailscale:") && !store.tombstones.contains(&removed.id) {
            store.tombstones.push(removed.id.clone());
        }
        if removed.source == SshHostSource::Config {
            let key = removed.key();
            if !store.tombstones.contains(&key) {
                store.tombstones.push(key);
            }
        }
    }
    save_store(path, &store)?;
    Ok(store.hosts)
}

pub fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Build a live SSH target summary for a host. Shared by the Tauri command and
/// integration QA tests; callers hold the credential transaction when probing
/// mutable credentials. This never touches daemon-stored passwords.
pub async fn ssh_test_connection_summary(host: SshHost) -> SshTargetSummary {
    let result = runtime::detect(&host).await;
    let reachable = result.is_ok();
    let (environment, diagnostic) = match result {
        Ok(environment) => (Some(environment), None),
        Err(error) => (None, Some(error)),
    };
    SshTargetSummary {
        host,
        reachable,
        last_error: diagnostic.as_ref().map(|e| e.message.clone()),
        environment,
        helper: None,
        diagnostic,
        checked_at: now_millis(),
    }
}

pub async fn persist_connection_os(
    path: PathBuf,
    summary: &mut SshTargetSummary,
) -> Result<(), IpcError> {
    if let Some(environment) = &summary.environment {
        let os = environment.os;
        let probed_host = summary.host.clone();
        if let Some(updated) =
            run_blocking(move || persist_discovered_ssh_os(&path, &probed_host, os)).await?
        {
            summary.host = updated;
        }
    }
    Ok(())
}

pub async fn clear_password_in_daemon<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    host: SshHost,
) -> Result<(), IpcError> {
    password::clear(&host)?;
    match daemon_client
        .send_request(DaemonRequest::SshPassword {
            host,
            password: None,
        })
        .await?
    {
        DaemonResponse::Pong => Ok(()),
        DaemonResponse::WorktreeError { error } => Err(error),
        _ => Err(IpcError::internal(
            "Daemon does not support SSH password credentials",
        )),
    }
}

pub async fn set_password_in_daemon<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    host: SshHost,
    password_value: Password,
) -> Result<(), IpcError> {
    let _transaction = lock_ssh_credential_transaction(&host).await;
    let credential_host = host.clone();
    let credential = password_value.clone();
    run_blocking(move || password::set(&credential_host, credential)).await?;
    match daemon_client
        .send_request(DaemonRequest::SshPassword {
            host: host.clone(),
            password: Some(password_value),
        })
        .await
    {
        Ok(DaemonResponse::Pong) => Ok(()),
        result => {
            password::clear(&host)?;
            match result {
                Err(error) | Ok(DaemonResponse::WorktreeError { error }) => Err(error),
                _ => Err(IpcError::internal(
                    "Daemon does not support SSH password credentials",
                )),
            }
        }
    }
}

pub async fn test_connection_with_daemon<L: DaemonLifecycle>(
    path: PathBuf,
    daemon_client: &DaemonClient<L>,
    host: SshHost,
    candidate_password: Option<Password>,
) -> Result<SshTargetSummary, IpcError> {
    let _transaction = lock_ssh_credential_transaction(&host).await;
    if let Some(candidate_password) = candidate_password {
        let candidate = password::push_candidate(&host, candidate_password)?;
        let mut summary = ssh_test_connection_summary(host.clone()).await;
        drop(candidate);
        persist_connection_os(path, &mut summary).await?;
        return Ok(summary);
    }
    let mut summary = ssh_test_connection_summary(host.clone()).await;
    persist_connection_os(path, &mut summary).await?;
    let authentication_stage_failed = summary
        .diagnostic
        .as_ref()
        .and_then(|e| e.details.as_ref())
        .and_then(|v| v.get("stage"))
        .and_then(|v| v.as_str())
        == Some("authentication");
    if authentication_stage_failed {
        clear_password_in_daemon(daemon_client, host).await?;
    }
    Ok(summary)
}

pub async fn host_resources(
    path: PathBuf,
    host_id: String,
) -> Result<HostResourceSnapshot, IpcError> {
    let host = run_blocking(move || projects::enabled_host(&path, &host_id)).await?;
    let environment = runtime::detect(&host).await?;
    resources::sample(&host, &environment).await
}

pub async fn host_processes(
    path: PathBuf,
    host_id: String,
) -> Result<ProcessListSnapshot, IpcError> {
    let host = run_blocking(move || projects::enabled_host(&path, &host_id)).await?;
    let environment = runtime::detect(&host).await?;
    let result = resources::sample_processes(&host, &environment).await;
    if let Err(ref error) = result {
        if matches!(error.code, IpcErrorCode::IoError) {
            runtime::invalidate(&host);
        }
    }
    result
}

pub async fn host_kill_process(
    path: PathBuf,
    host_id: String,
    pid: u32,
    started_at: Option<u64>,
) -> Result<(), IpcError> {
    let host = run_blocking(move || projects::enabled_host(&path, &host_id)).await?;
    let environment = runtime::detect(&host).await?;
    let result = resources::kill_process(&host, &environment, pid, started_at).await;
    if let Err(ref error) = result {
        if matches!(error.code, IpcErrorCode::IoError) {
            runtime::invalidate(&host);
        }
    }
    result
}

pub async fn remove_integration_by_host_id(
    path: PathBuf,
    host_id: String,
) -> Result<RemoteRemovalReport, IpcError> {
    let host = run_blocking(move || {
        load_store(&path)?
            .hosts
            .into_iter()
            .find(|host| host.id == host_id)
            .ok_or_else(|| IpcError::new(IpcErrorCode::InvalidArgument, "Unknown SSH host"))
    })
    .await?;
    let environment = runtime::detect(&host).await?;
    operations::remove_integration(&host, &environment).await
}

pub async fn list_remote_worktrees(
    store: PathBuf,
    workspace_id: String,
) -> Result<Vec<worktree::RemoteWorktree>, IpcError> {
    let id = workspace_id.clone();
    let (project, host) = run_blocking(move || projects::resolve(&store, &id)).await?;
    let environment = runtime::detect_for(&host, project.platform).await?;
    worktree::list_remote(&host, &environment, &project.repo_root).await
}

pub async fn create_remote_worktree(
    store: PathBuf,
    workspace_id: String,
    slug: String,
    base_ref: Option<String>,
) -> Result<worktree::RemoteWorktree, IpcError> {
    let id = workspace_id.clone();
    let (project, host) = run_blocking(move || projects::resolve(&store, &id)).await?;
    let environment = runtime::detect_for(&host, project.platform).await?;
    let ws_segment = worktree::derive_ws_segment(&workspace_id)?;
    let wt_path = worktree::remote_worktree_path(
        environment.platform,
        &project.repo_root,
        &ws_segment,
        &slug,
    );
    worktree::create_remote(
        &host,
        &environment,
        &project.repo_root,
        &ws_segment,
        &slug,
        base_ref.as_deref(),
        &wt_path,
    )
    .await?;
    let worktrees = worktree::list_remote(&host, &environment, &project.repo_root).await?;
    let norm_wt_path = wt_path.replace('\\', "/").trim_end_matches('/').to_string();
    worktrees
        .into_iter()
        .find(|wt| {
            wt.path == wt_path || wt.path.replace('\\', "/").trim_end_matches('/') == norm_wt_path
        })
        .ok_or_else(|| {
            IpcError::new(
                IpcErrorCode::ParseError,
                format!("Created worktree not found at {wt_path} after creation"),
            )
        })
}

pub async fn preview_remote_worktree_delete(
    store: PathBuf,
    workspace_id: String,
    path: String,
) -> Result<BranchDeletionPreview, IpcError> {
    let (project, host) = run_blocking(move || projects::resolve(&store, &workspace_id)).await?;
    let environment = runtime::detect_for(&host, project.platform).await?;
    worktree::validate_path_inside_root(environment.platform, &project.repo_root, &path)?;
    worktree::preview_remote_delete(&host, &environment, &project.repo_root, &path).await
}

pub async fn delete_remote_worktree(
    store: PathBuf,
    workspace_id: String,
    path: String,
    force: bool,
) -> Result<String, IpcError> {
    let id = workspace_id.clone();
    let (project, host) = run_blocking(move || projects::resolve(&store, &id)).await?;
    let environment = runtime::detect_for(&host, project.platform).await?;
    worktree::validate_path_inside_root(environment.platform, &project.repo_root, &path)?;
    worktree::remove_remote(&host, &environment, &project.repo_root, &path, force).await?;
    // Both `<dir>/<ws>/<slug>` and the legacy `<dir>/wt-<slug>` layout name their slug.
    Ok(ferryx_worktree::naming::slug_from_worktree_path(&path).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SshAuthMethod;

    #[test]
    fn store_round_trips_through_json() {
        let store = SshHostStore {
            hosts: vec![SshHost {
                os: None,
                id: "h1".into(),
                label: "win".into(),
                hostname: "maho-win".into(),
                username: Some("sook".into()),
                port: Some(2200),
                identity_file: None,
                jump_host: None,
                source: SshHostSource::Config,
                auth_method: SshAuthMethod::Agent,
                disabled: None,
                shell: None,
            }],
            tombstones: vec!["maho-win:22".into()],
        };
        let text = serde_json::to_string(&store).expect("serialize");
        let back: SshHostStore = serde_json::from_str(&text).expect("deserialize");
        assert_eq!(back.hosts.len(), 1);
        assert_eq!(back.tombstones, vec!["maho-win:22".to_string()]);
    }

    #[test]
    fn default_store_is_empty() {
        let store: SshHostStore = serde_json::from_str("{}").expect("deserialize");
        assert!(store.hosts.is_empty());
        assert!(store.tombstones.is_empty());
    }

    #[test]
    fn resilient_store_keeps_latest_duplicate_host_id() {
        let json = r#"{
            "hosts": [
                {
                    "id": "ssh-build",
                    "label": "Windows",
                    "hostname": "maho-win",
                    "source": "config",
                    "authMethod": "agent"
                },
                {
                    "id": "ssh-build",
                    "label": "Linux",
                    "hostname": "omarchy",
                    "source": "config",
                    "authMethod": "agent"
                }
            ]
        }"#;
        let store: SshHostStore = serde_json::from_str(json).expect("deserialize duplicate ids");
        assert_eq!(store.hosts.len(), 1);
        assert_eq!(store.hosts[0].label, "Linux");
        assert_eq!(store.hosts[0].hostname, "omarchy");
    }

    #[test]
    fn import_preserves_corrupt_store_bytes() {
        let dir = tempfile::tempdir().expect("temporary store");
        let path = dir.path().join("ssh_hosts.json");
        let original = b"{\"hosts\": [\n  {\"id\": \"saved-host\"},";
        std::fs::write(&path, original).expect("seed corrupt store");

        let result = import_config_into_store(&path, "Host new-box\n  HostName new.example\n");
        let saved = std::fs::read(&path).expect("read inventory after import");
        assert_eq!(
            (
                result.as_ref().err().map(|error| error.code.clone()),
                saved.as_slice()
            ),
            (Some(IpcErrorCode::ParseError), original.as_slice()),
        );
        assert!(!path.with_extension("json.tmp").exists());
    }

    #[test]
    fn import_creates_missing_store() {
        let dir = tempfile::tempdir().expect("temporary store");
        let path = dir.path().join("new-data").join("ssh_hosts.json");
        assert!(!path.exists());

        let hosts = import_config_into_store(&path, "Host new-box\n  HostName new.example\n")
            .expect("import into missing store");
        let saved: SshHostStore =
            serde_json::from_slice(&std::fs::read(&path).expect("read new store"))
                .expect("parse new store");
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].hostname, "new.example");
        assert_eq!(saved.hosts, hosts);
        assert!(saved.tombstones.is_empty());
    }

    #[test]
    fn explicit_import_restores_a_previously_deleted_config_host() {
        let dir = tempfile::tempdir().expect("temporary store");
        let path = dir.path().join("ssh_hosts.json");
        save_store(
            &path,
            &SshHostStore {
                hosts: Vec::new(),
                tombstones: vec!["dev@dev.example:22".into(), "other.example:22".into()],
            },
        )
        .expect("seed store");

        let hosts =
            import_config_into_store(&path, "Host dev-box\n  HostName dev.example\n  User dev\n")
                .expect("import config");

        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].label, "dev-box");
        let saved = load_store(&path).expect("load saved store");
        assert_eq!(saved.hosts, hosts);
        assert_eq!(saved.tombstones, vec!["other.example:22"]);
    }

    #[test]
    fn repeated_import_preserves_existing_hosts_without_duplicates() {
        let dir = tempfile::tempdir().expect("temporary store");
        let path = dir.path().join("ssh_hosts.json");
        let config = "Host dev-box\n  HostName dev.example\n  User dev\n";
        let mut hosts = import_aliases(&parse_ssh_config(config), &[]);
        hosts[0].label = "My development machine".into();
        save_store(
            &path,
            &SshHostStore {
                hosts: hosts.clone(),
                tombstones: Vec::new(),
            },
        )
        .expect("seed store");

        let imported = import_config_into_store(&path, config).expect("import config");

        assert_eq!(imported, hosts);
        assert_eq!(load_store(&path).expect("load saved store").hosts, hosts);
    }

    #[test]
    fn changed_config_alias_replaces_endpoint_without_duplicate_id() {
        let dir = tempfile::tempdir().expect("temporary store");
        let path = dir.path().join("ssh_hosts.json");
        let windows = "Host build\n  HostName maho-win\n";
        let linux = "Host build\n  HostName omarchy\n";

        let first = import_config_into_store(&path, windows).expect("import windows endpoint");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].hostname, "maho-win");

        let second = import_config_into_store(&path, linux).expect("replace with linux endpoint");
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].id, first[0].id);
        assert_eq!(second[0].hostname, "omarchy");
        assert_eq!(load_store(&path).expect("load saved store").hosts, second);
    }

    #[test]
    fn explicit_config_file_is_read_and_parsed_from_its_own_path() {
        let dir = tempfile::tempdir().expect("temporary dir");
        let path = dir.path().join("work-ssh-config");
        std::fs::write(
            &path,
            "Host work-box\n  HostName work.example\n  User dev\n",
        )
        .expect("write config");

        let result = read_ssh_config_file(&path).expect("read config");

        assert!(result.exists);
        assert_eq!(result.path, path.to_string_lossy());
        assert_eq!(result.hosts.len(), 1);
        assert_eq!(result.hosts[0].label, "work-box");
        assert_eq!(result.hosts[0].hostname, "work.example");
        assert_eq!(result.hosts[0].username, Some("dev".into()));
    }

    #[test]
    fn missing_config_file_reports_absence_instead_of_failing() {
        let dir = tempfile::tempdir().expect("temporary dir");
        let path = dir.path().join("absent-config");

        let result = read_ssh_config_file(&path).expect("read config");

        assert!(!result.exists);
        assert!(result.hosts.is_empty());
        assert!(result.raw_text.is_empty());
    }

    #[test]
    fn expand_tilde_path_resolves_home_and_subpaths() {
        let home = Path::new("/Users/testuser");
        assert_eq!(
            expand_tilde_path("~", Some(home)),
            PathBuf::from("/Users/testuser")
        );
        assert_eq!(
            expand_tilde_path("~/work/ssh-config", Some(home)),
            PathBuf::from("/Users/testuser/work/ssh-config")
        );
        assert_eq!(
            expand_tilde_path("~\\work\\ssh-config", Some(home)),
            PathBuf::from("/Users/testuser/work/ssh-config")
        );
        assert_eq!(
            expand_tilde_path("/var/ssh/config", Some(home)),
            PathBuf::from("/var/ssh/config")
        );
        assert_eq!(
            expand_tilde_path("~/work/ssh-config", None),
            PathBuf::from("~/work/ssh-config")
        );
    }

    #[test]
    fn system_config_result_parses_sample_content() {
        let sample = "\
Host dev-box
    HostName 10.0.0.1
    User ubuntu
    Port 2222
";
        let parsed = parse_ssh_config(sample);
        let hosts = import_aliases(&parsed, &[]);
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].label, "dev-box");
        assert_eq!(hosts[0].hostname, "10.0.0.1");
        assert_eq!(hosts[0].username, Some("ubuntu".into()));
        assert_eq!(hosts[0].port, Some(2222));
    }

    #[test]
    fn resilient_store_skips_malformed_host_and_retains_valid() {
        let json = r#"{
            "hosts": [
                {
                    "invalidField": "completely broken entry",
                    "port": "not-a-number"
                },
                {
                    "id": "valid-1",
                    "name": "omaki",
                    "host": "100.91.254.71",
                    "user": "indo",
                    "port": 22
                }
            ],
            "tombstones": []
        }"#;
        let store: SshHostStore = serde_json::from_str(json).expect("deserialize resilient store");
        assert_eq!(store.hosts.len(), 1);
        assert_eq!(store.hosts[0].id, "valid-1");
        assert_eq!(store.hosts[0].label, "omaki");
        assert_eq!(store.hosts[0].hostname, "100.91.254.71");
        assert_eq!(store.hosts[0].username.as_deref(), Some("indo"));
    }

    #[test]
    fn save_store_invalidates_memoized_host_store() {
        let dir = tempfile::tempdir().expect("temporary store");
        let path = dir.path().join("ssh_hosts.json");
        let host = SshHost {
            os: None,
            id: "h1".into(),
            label: "Host 1".into(),
            hostname: "127.0.0.1".into(),
            username: None,
            port: None,
            identity_file: None,
            jump_host: None,
            source: SshHostSource::Manual,
            auth_method: SshAuthMethod::Agent,
            disabled: None,
            shell: None,
        };
        save_store(
            &path,
            &SshHostStore {
                hosts: vec![host.clone()],
                tombstones: vec![],
            },
        )
        .expect("initial save");

        let read1 = projects::enabled_host(&path, "h1").expect("enabled host 1");
        assert_eq!(read1.disabled, None);

        let mut disabled_host = host.clone();
        disabled_host.disabled = Some(true);
        save_store(
            &path,
            &SshHostStore {
                hosts: vec![disabled_host],
                tombstones: vec![],
            },
        )
        .expect("save disabled host");

        let err = projects::enabled_host(&path, "h1").expect_err("should reject disabled host");
        assert_eq!(
            err.details
                .as_ref()
                .and_then(|d| d.get("reason"))
                .and_then(|r| r.as_str()),
            Some("hostDisabled")
        );
    }
}

#[cfg(test)]
mod credential_transaction_lock_tests {
    use super::*;
    use crate::SshAuthMethod;

    fn test_host(id: &str, hostname: &str, jump_host: Option<&str>) -> SshHost {
        SshHost {
            os: None,
            id: id.into(),
            label: hostname.into(),
            hostname: hostname.into(),
            username: Some("alice".into()),
            port: Some(22),
            identity_file: None,
            jump_host: jump_host.map(str::to_string),
            source: SshHostSource::Manual,
            auth_method: SshAuthMethod::Password,
            disabled: None,
            shell: None,
        }
    }

    #[tokio::test]
    async fn distinct_hosts_acquire_credential_locks_concurrently() {
        let host_a = test_host("id-a", "cred-lock-a.example", None);
        let host_b = test_host("id-b", "cred-lock-b.example", None);

        let guard_a = lock_ssh_credential_transaction(&host_a).await;
        let lock_b = ssh_credential_transaction_lock(&host_b);
        let guard_b = lock_b
            .try_lock_owned()
            .expect("holding Host A's credential lock must not block Host B");

        drop(guard_b);
        drop(guard_a);
    }

    #[tokio::test]
    async fn canonical_same_host_serializes_and_prunes_expired_entries() {
        let host_a = test_host("id-1", "cred-lock-same.example", Some("bastion1, bastion2"));
        let host_a_variant = test_host("id-2", "cred-lock-same.example", Some("bastion1,bastion2"));
        assert_eq!(
            ssh_credential_transaction_key(&host_a),
            ssh_credential_transaction_key(&host_a_variant),
        );

        let guard = lock_ssh_credential_transaction(&host_a).await;
        let same_lock = ssh_credential_transaction_lock(&host_a_variant);
        assert!(
            same_lock.try_lock().is_err(),
            "same canonical endpoint must share one serialized transaction lock"
        );
        drop(same_lock);
        drop(guard);

        // Trigger pruning via an unrelated lookup and confirm the dropped entry was evicted.
        let other = test_host("id-other", "cred-lock-prune-trigger.example", None);
        let _other_guard = lock_ssh_credential_transaction(&other).await;
        let map = SSH_CREDENTIAL_TRANSACTIONS
            .get()
            .expect("transaction map initialized");
        let entries = map.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            !entries.contains_key(&ssh_credential_transaction_key(&host_a)),
            "expired Weak lock entry must be pruned to prevent unbounded map growth"
        );
    }

    #[test]
    fn persist_discovered_ssh_os_batch_fences_deleted_and_rerouted_hosts_in_one_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ssh-hosts.json");
        let h1 = test_host("ts-1", "100.64.0.1", None);
        let h2 = test_host("ts-2", "100.64.0.2", None);
        let h3_deleted = test_host("ts-3", "100.64.0.3", None);
        let mut h2_rerouted = h2.clone();
        h2_rerouted.hostname = "100.64.0.99".into();

        save_store(
            &path,
            &SshHostStore {
                hosts: vec![h1.clone(), h2_rerouted.clone()],
                tombstones: Vec::new(),
            },
        )
        .unwrap();

        let (hosts, updates) = persist_discovered_ssh_os_batch(
            &path,
            &[
                (h1.clone(), Some(Platform::Linux)),
                (h2.clone(), Some(Platform::Macos)),
                (h3_deleted.clone(), Some(Platform::Windows)),
            ],
        )
        .unwrap();
        assert_eq!(hosts.len(), 2);
        assert_eq!(updates.len(), 3);
        assert_eq!(
            updates[0].as_ref().and_then(|h| h.os),
            Some(Platform::Linux)
        );
        assert!(updates[1].is_none(), "rerouted endpoint must be fenced");
        assert!(updates[2].is_none(), "deleted host must be fenced");

        let reloaded = load_store(&path).unwrap();
        assert_eq!(reloaded.hosts[0].os, Some(Platform::Linux));
        assert_eq!(reloaded.hosts[1].os, None);
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_persist_discovered_ssh_os_batch_100_peers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ssh-hosts.json");
        let hosts: Vec<SshHost> = (0..100usize)
            .map(|idx| {
                test_host(
                    &format!("tailscale:n{idx:03}"),
                    &format!("100.64.0.{idx}"),
                    None,
                )
            })
            .collect();
        save_store(
            &path,
            &SshHostStore {
                hosts: hosts.clone(),
                tombstones: Vec::new(),
            },
        )
        .unwrap();
        let entries: Vec<(SshHost, Option<Platform>)> = hosts
            .into_iter()
            .map(|host| (host, Some(Platform::Linux)))
            .collect();

        let started = std::time::Instant::now();
        let (saved_hosts, updates) = persist_discovered_ssh_os_batch(&path, &entries).unwrap();
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(saved_hosts.len(), 100);
        assert!(updates.iter().all(Option::is_some));
        println!(
            "10WH_BENCH ipc_ssh::persist_discovered_ssh_os_batch peers=100 elapsed_ms={elapsed_ms:.3}"
        );
    }
}
