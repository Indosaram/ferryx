use crate::journal::{
    list_run_summaries, parse_run_checkpoint, resolve_dag_runs_dir, DagJournalError,
    DagRunSnapshot, DagRunSummary,
};
use ferryx_foundation::blocking::run_blocking;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DagRunUpdatedPayload {
    pub project_path: String,
    pub generation: u64,
    pub snapshot: DagRunSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DagWatchFailureCode {
    HelperMissing,
    CapabilityMissing,
    Authentication,
    Unavailable,
}

impl std::fmt::Display for DagWatchFailureCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HelperMissing => write!(f, "helper_missing"),
            Self::CapabilityMissing => write!(f, "capability_missing"),
            Self::Authentication => write!(f, "authentication"),
            Self::Unavailable => write!(f, "unavailable"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DagWatchFailurePayload {
    pub project_path: String,
    pub host_id: String,
    pub code: DagWatchFailureCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DagWatchProjectResponse {
    pub project_path: String,
    pub generation: Option<u64>,
    pub runs: Vec<DagRunSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<DagWatchFailurePayload>,
}

/// Transport-neutral DAG watcher event forwarded to a frontend emitter callback.
#[derive(Debug, Clone)]
pub enum DagEvent {
    RunUpdated(DagRunUpdatedPayload),
    WatchStatus(DagWatchFailurePayload),
}

pub type DagEventSink = Arc<dyn Fn(DagEvent) + Send + Sync>;

struct ActiveWatcher {
    generation: u64,
    cancel_tx: tokio::sync::watch::Sender<bool>,
}

static NEXT_WATCHER_GENERATION: AtomicU64 = AtomicU64::new(1);

fn dag_active_watchers() -> &'static Mutex<HashMap<String, ActiveWatcher>> {
    static ACTIVE_WATCHERS: OnceLock<Mutex<HashMap<String, ActiveWatcher>>> = OnceLock::new();
    ACTIVE_WATCHERS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn register_watcher(key: &str) -> Option<(u64, tokio::sync::watch::Receiver<bool>)> {
    let mut watchers = dag_active_watchers()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if watchers.contains_key(key) {
        return None;
    }
    let generation = NEXT_WATCHER_GENERATION.fetch_add(1, Ordering::Relaxed);
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    watchers.insert(
        key.to_string(),
        ActiveWatcher {
            generation,
            cancel_tx,
        },
    );
    dag_watched_roots()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(key.to_string());
    Some((generation, cancel_rx))
}

pub fn unregister_watcher(key: &str, expected_generation: u64) {
    let mut watchers = dag_active_watchers()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(entry) = watchers.get(key) {
        if entry.generation == expected_generation {
            watchers.remove(key);
            dag_watched_roots()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(key);
        }
    }
}

pub fn watcher_generation(key: &str) -> Option<u64> {
    dag_active_watchers()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(key)
        .map(|watcher| watcher.generation)
}

pub fn dag_watched_roots() -> &'static Mutex<HashSet<String>> {
    static DAG_WATCHED_ROOTS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    DAG_WATCHED_ROOTS.get_or_init(|| Mutex::new(HashSet::new()))
}

pub fn canonical_project_key(project_path: &str) -> String {
    std::fs::canonicalize(project_path)
        .map(|canonical| {
            ferryx_foundation::util::normalize_process_cwd(&canonical)
                .to_string_lossy()
                .to_string()
        })
        .unwrap_or_else(|_| project_path.to_string())
}

pub fn load_current_snapshots(project_path: &str) -> Vec<DagRunSnapshot> {
    let runs_dir = resolve_dag_runs_dir(Path::new(project_path));
    if !runs_dir.is_dir() {
        return Vec::new();
    }
    let mut snapshots = Vec::new();
    let Ok(entries) = std::fs::read_dir(&runs_dir) else {
        return snapshots;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && path.extension().is_some_and(|ext| ext == "json") {
            if let Ok(content) = std::fs::read_to_string(&path) {
                if let Ok(snapshot) = parse_run_checkpoint(&content) {
                    snapshots.push(snapshot);
                }
            }
        }
    }
    snapshots.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    snapshots
}

/// Registers a per-project dag journal watcher (idempotent per canonical path) and
/// returns the current run inventory and canonical project path so the UI can
/// hydrate immediately.
pub async fn watch_project(
    project_path: String,
    sink: DagEventSink,
) -> Result<DagWatchProjectResponse, IpcError> {
    let canonical = run_blocking(move || Ok(canonical_project_key(&project_path))).await?;
    let registration = register_watcher(&canonical);
    let response_generation = registration
        .as_ref()
        .map(|(generation, _)| *generation)
        .or_else(|| watcher_generation(&canonical));
    if let Some((generation, mut cancel_rx)) = registration {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<(String, DagRunSnapshot)>(100);
        crate::watcher::spawn_dag_watcher(PathBuf::from(&canonical), tx);
        let watched_key = canonical.clone();
        tokio::spawn(ferryx_foundation::task::boxed(async move {
            loop {
                tokio::select! {
                    changed = cancel_rx.changed() => {
                        if changed.is_err() || *cancel_rx.borrow() {
                            break;
                        }
                    }
                    maybe_item = rx.recv() => {
                        match maybe_item {
                            Some((tagged, snapshot)) => {
                                let payload = DagRunUpdatedPayload {
                                    project_path: tagged,
                                    generation,
                                    snapshot,
                                };
                                sink(DagEvent::RunUpdated(payload));
                            }
                            None => break,
                        }
                    }
                }
            }
            unregister_watcher(&watched_key, generation);
        }));
    }
    let snapshot_project = canonical.clone();
    let runs = run_blocking(move || Ok(load_current_snapshots(&snapshot_project))).await?;
    Ok(DagWatchProjectResponse {
        project_path: canonical,
        generation: response_generation,
        runs,
        failure: None,
    })
}

pub fn unwatch_project(project_path: &str) {
    let mut watchers = dag_active_watchers()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(entry) = watchers.remove(project_path) {
        let _ = entry.cancel_tx.send(true);
        dag_watched_roots()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(project_path);
    }
}

/// Scans one level of sibling directories under each registered project root for
/// repositories that carry a dag journal, so runs rooted in a directory Ferryx never
/// registered (e.g. an agent session resumed from a different cwd) still reach the store.
pub async fn discover_watch_roots(project_roots: Vec<String>) -> Result<Vec<String>, IpcError> {
    run_blocking(move || {
        let mut discovered: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for root in &project_roots {
            let path = PathBuf::from(root);
            if !path.is_absolute() {
                continue;
            }
            let Some(parent) = path.parent() else {
                continue;
            };
            let Ok(entries) = std::fs::read_dir(parent) else {
                continue;
            };
            for entry in entries.flatten() {
                let child = entry.path();
                if !child.is_dir() {
                    continue;
                }
                let Some(name) = child.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if name.starts_with('.') || name == "node_modules" || name == "target" {
                    continue;
                }
                if !child.join(".omo/senpi-task/dag/runs").is_dir() {
                    continue;
                }
                let key = child.to_string_lossy().to_string();
                if key == *root || !seen.insert(key.clone()) {
                    continue;
                }
                discovered.push(key);
            }
        }
        Ok(discovered)
    })
    .await
}

pub async fn list_runs(project_path: String) -> Result<Vec<DagRunSummary>, IpcError> {
    run_blocking(move || {
        let path = PathBuf::from(&project_path);
        let runs_dir = resolve_dag_runs_dir(&path);
        if !runs_dir.exists() {
            return Ok(Vec::new());
        }
        list_run_summaries(&runs_dir).map_err(|err| match err {
            DagJournalError::Json(_) => IpcError::new(IpcErrorCode::ParseError, err.to_string()),
            DagJournalError::Io(_) => IpcError::new(IpcErrorCode::IoError, err.to_string()),
            DagJournalError::UnknownWaveNode { .. } => {
                IpcError::new(IpcErrorCode::ParseError, err.to_string())
            }
        })
    })
    .await
}

pub async fn get_run(
    project_path: String,
    run_id: String,
) -> Result<Option<DagRunSnapshot>, IpcError> {
    run_blocking(move || {
        let path = PathBuf::from(&project_path);
        let runs_dir = resolve_dag_runs_dir(&path);
        if !runs_dir.exists() {
            return Ok(None);
        }

        let clean_id = run_id.strip_prefix("dag_").unwrap_or(&run_id);
        let candidates = [
            runs_dir.join(format!("dag_{clean_id}.json")),
            runs_dir.join(format!("{run_id}.json")),
            runs_dir.join(&run_id),
        ];

        for candidate in &candidates {
            if candidate.is_file() {
                let content = std::fs::read_to_string(candidate).map_err(|e| {
                    IpcError::new(IpcErrorCode::IoError, format!("failed to read file: {e}"))
                })?;
                let snapshot = parse_run_checkpoint(&content).map_err(|e| {
                    IpcError::new(
                        IpcErrorCode::ParseError,
                        format!("failed to parse checkpoint: {e}"),
                    )
                })?;
                return Ok(Some(snapshot));
            }
        }

        if let Ok(entries) = std::fs::read_dir(&runs_dir) {
            for entry in entries.flatten() {
                let entry_path = entry.path();
                if entry_path.is_file() && entry_path.extension().is_some_and(|ext| ext == "json") {
                    if let Ok(content) = std::fs::read_to_string(&entry_path) {
                        if let Ok(snapshot) = parse_run_checkpoint(&content) {
                            if snapshot.run_id == run_id || snapshot.run_id == clean_id {
                                return Ok(Some(snapshot));
                            }
                        }
                    }
                }
            }
        }

        Ok(None)
    })
    .await
}

pub async fn read_node_artifact(
    project_path: String,
    relative_path: String,
) -> Result<String, IpcError> {
    run_blocking(move || {
        let trimmed = relative_path.trim();
        if trimmed.is_empty() {
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                "artifact relative path cannot be empty",
            ));
        }

        let rel = Path::new(trimmed);
        let bytes = trimmed.as_bytes();
        let is_windows_drive =
            bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
        if rel.is_absolute()
            || rel.has_root()
            || trimmed.starts_with('/')
            || trimmed.starts_with('\\')
            || is_windows_drive
        {
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                "artifact path must be relative, not absolute",
            ));
        }

        for comp in rel.components() {
            match comp {
                std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                    return Err(IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        "artifact path must be relative, not absolute",
                    ));
                }
                std::path::Component::ParentDir => {
                    return Err(IpcError::new(
                        IpcErrorCode::PermissionDenied,
                        "parent directory traversal ('..') is strictly forbidden",
                    ));
                }
                _ => {}
            }
        }

        let canonical_project = std::fs::canonicalize(&project_path)
            .map(|p| ferryx_foundation::util::normalize_process_cwd(&p))
            .map_err(|e| {
                IpcError::new(
                    IpcErrorCode::NotFound,
                    format!("failed to canonicalize project path: {e}"),
                )
            })?;

        let candidate = canonical_project.join(rel);
        let candidate_nested = canonical_project.join(".omo").join("senpi-task").join(rel);

        let target_path = if candidate.is_file() {
            candidate
        } else if candidate_nested.is_file() {
            candidate_nested
        } else {
            return Err(IpcError::new(
                IpcErrorCode::NotFound,
                format!("artifact file not found at: {trimmed}"),
            ));
        };

        let canonical_target = std::fs::canonicalize(&target_path)
            .map(|p| ferryx_foundation::util::normalize_process_cwd(&p))
            .map_err(|e| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("failed to canonicalize artifact path: {e}"),
                )
            })?;

        if !canonical_target.starts_with(&canonical_project) {
            return Err(IpcError::new(
                IpcErrorCode::PermissionDenied,
                "artifact path escapes project root boundary",
            ));
        }

        std::fs::read_to_string(&canonical_target).map_err(|e| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!("failed to read artifact file: {e}"),
            )
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE_F107: &str =
        include_str!("testdata/dag_f107f318-ac78-46a2-b8c6-584b4e10eaa7.json");

    #[test]
    fn dag_run_snapshot_forwards_checkpoint_session_ids() {
        let with_session_ids = r#"{
            "runId": "dag-session-ids",
            "runKey": "session-ids",
            "name": "Session ids",
            "status": "running",
            "rootSessionId": "01a055f9-a8de-7619-a1f5-81ca62e3d3b1",
            "parentSessionId": "01a055f9-a8de-7619-a1f5-81ca62e3d3b2",
            "nodes": [],
            "edges": [],
            "waves": [],
            "criticalPath": [],
            "bottlenecks": []
        }"#;
        let without_session_ids = r#"{
            "runId": "dag-no-session-ids",
            "runKey": "no-session-ids",
            "name": "No session ids",
            "status": "completed",
            "nodes": [],
            "edges": [],
            "waves": [],
            "criticalPath": [],
            "bottlenecks": []
        }"#;

        let with_ids = parse_run_checkpoint(with_session_ids).expect("parse checkpoint with ids");
        assert_eq!(
            with_ids.root_session_id.as_deref(),
            Some("01a055f9-a8de-7619-a1f5-81ca62e3d3b1")
        );
        assert_eq!(
            with_ids.parent_session_id.as_deref(),
            Some("01a055f9-a8de-7619-a1f5-81ca62e3d3b2")
        );
        let serialized = serde_json::to_value(&with_ids).expect("serialize checkpoint with ids");
        assert_eq!(
            serialized["rootSessionId"].as_str(),
            Some("01a055f9-a8de-7619-a1f5-81ca62e3d3b1")
        );
        assert_eq!(
            serialized["parentSessionId"].as_str(),
            Some("01a055f9-a8de-7619-a1f5-81ca62e3d3b2")
        );

        let without_ids =
            parse_run_checkpoint(without_session_ids).expect("parse checkpoint without ids");
        assert_eq!(without_ids.root_session_id, None);
        assert_eq!(without_ids.parent_session_id, None);
        let serialized =
            serde_json::to_value(&without_ids).expect("serialize checkpoint without ids");
        assert!(serialized.get("rootSessionId").is_none());
        assert!(serialized.get("parentSessionId").is_none());
    }

    #[tokio::test]
    async fn test_dag_list_runs_empty_for_missing_dir() {
        let temp = tempfile::tempdir().expect("tempdir");
        let result = list_runs(temp.path().to_string_lossy().to_string())
            .await
            .expect("runs list");
        assert!(result.is_empty());
    }

    #[tokio::test]
    async fn test_dag_list_and_get_runs_success() {
        let temp = tempfile::tempdir().expect("tempdir");
        let runs_dir = temp.path().join(".omo/senpi-task/dag/runs");
        std::fs::create_dir_all(&runs_dir).expect("create runs dir");
        let file_path = runs_dir.join("dag_f107f318-ac78-46a2-b8c6-584b4e10eaa7.json");
        std::fs::write(&file_path, FIXTURE_F107).expect("write checkpoint");

        let project_str = temp.path().to_string_lossy().to_string();
        let list = list_runs(project_str.clone()).await.expect("list runs");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].run_id, "dag_f107f318-ac78-46a2-b8c6-584b4e10eaa7");

        let run_direct = get_run(
            project_str.clone(),
            "f107f318-ac78-46a2-b8c6-584b4e10eaa7".into(),
        )
        .await
        .expect("get run");
        assert!(run_direct.is_some());
        assert_eq!(
            run_direct.unwrap().run_id,
            "dag_f107f318-ac78-46a2-b8c6-584b4e10eaa7"
        );

        let run_with_prefix = get_run(
            project_str.clone(),
            "dag_f107f318-ac78-46a2-b8c6-584b4e10eaa7".into(),
        )
        .await
        .expect("get run with prefix");
        assert!(run_with_prefix.is_some());

        let missing = get_run(project_str, "nonexistent".into())
            .await
            .expect("get missing run");
        assert!(missing.is_none());
    }

    #[tokio::test]
    async fn test_dag_read_node_artifact_security_and_success() {
        let temp = tempfile::tempdir().expect("tempdir");
        let project_str = temp.path().to_string_lossy().to_string();

        let artifact_dir = temp.path().join(".omo/senpi-task/dag/results/dag_123");
        std::fs::create_dir_all(&artifact_dir).expect("create artifact dir");
        let artifact_file = artifact_dir.join("step_1.txt");
        std::fs::write(&artifact_file, "Hello from deliverable artifact!").expect("write artifact");

        // 1. Successful read
        let content = read_node_artifact(
            project_str.clone(),
            ".omo/senpi-task/dag/results/dag_123/step_1.txt".into(),
        )
        .await
        .expect("read artifact");
        assert_eq!(content, "Hello from deliverable artifact!");

        // 2. Successful read via nested fallback
        let content_nested =
            read_node_artifact(project_str.clone(), "dag/results/dag_123/step_1.txt".into())
                .await
                .expect("read artifact nested");
        assert_eq!(content_nested, "Hello from deliverable artifact!");

        // 3. Reject empty
        let err_empty = read_node_artifact(project_str.clone(), "".into())
            .await
            .unwrap_err();
        assert_eq!(err_empty.code, IpcErrorCode::InvalidArgument);

        // 4. Reject parent directory traversal
        let err_traversal = read_node_artifact(project_str.clone(), "../secret.txt".into())
            .await
            .unwrap_err();
        assert_eq!(err_traversal.code, IpcErrorCode::PermissionDenied);

        // 5. Reject absolute path
        let err_abs = read_node_artifact(project_str.clone(), "/etc/passwd".into())
            .await
            .unwrap_err();
        assert_eq!(err_abs.code, IpcErrorCode::InvalidArgument);

        let err_win_abs = read_node_artifact(project_str.clone(), "C:\\secret.txt".into())
            .await
            .unwrap_err();
        assert_eq!(err_win_abs.code, IpcErrorCode::InvalidArgument);

        // 6. NotFound for nonexistent file
        let err_missing =
            read_node_artifact(project_str, "dag/results/dag_123/nonexistent.txt".into())
                .await
                .unwrap_err();
        assert_eq!(err_missing.code, IpcErrorCode::NotFound);
    }

    #[tokio::test]
    async fn test_dag_discover_watch_roots_finds_sibling_dag_repos() {
        let temp = tempfile::tempdir().expect("tempdir");
        let farm = temp.path();
        let alpha = farm.join("alpha");
        let gamma = farm.join("gamma");
        let hidden = farm.join(".hidden");
        for dir in [&alpha, &gamma, &hidden] {
            std::fs::create_dir_all(dir.join(".omo/senpi-task/dag/runs")).expect("create dag dir");
        }
        std::fs::create_dir_all(farm.join("plain")).expect("create plain dir");
        std::fs::write(
            alpha.join(".omo/senpi-task/dag/runs/dag_f107f318-ac78-46a2-b8c6-584b4e10eaa7.json"),
            FIXTURE_F107,
        )
        .expect("write checkpoint");

        let discovered = discover_watch_roots(vec![alpha.to_string_lossy().to_string()])
            .await
            .expect("discover");
        let mut sorted = discovered.clone();
        sorted.sort();
        assert_eq!(sorted, vec![gamma.to_string_lossy().to_string()]);

        let empty = discover_watch_roots(vec![
            ".".to_string(),
            "relative/path".to_string(),
            farm.join("empty-farm")
                .join("missing")
                .to_string_lossy()
                .to_string(),
        ])
        .await
        .expect("discover tolerant");
        assert!(empty.is_empty());

        let mut alpha_discovered = discover_watch_roots(vec![
            gamma.to_string_lossy().to_string(),
            hidden.to_string_lossy().to_string(),
        ])
        .await
        .expect("discover reverse");
        alpha_discovered.sort();
        let mut expected = vec![
            alpha.to_string_lossy().to_string(),
            gamma.to_string_lossy().to_string(),
        ];
        expected.sort();
        assert_eq!(alpha_discovered, expected);
    }

    #[tokio::test]
    async fn test_dag_watch_project_canonical_key_and_dedup() {
        let sink: DagEventSink = Arc::new(|_| {});
        let (_temp, canonical_path, relative_path) = run_blocking(|| {
            let temp = tempfile::tempdir().expect("tempdir");
            let runs_dir = temp.path().join(".omo/senpi-task/dag/runs");
            std::fs::create_dir_all(&runs_dir).expect("create runs dir");
            std::fs::write(
                runs_dir.join("dag_f107f318-ac78-46a2-b8c6-584b4e10eaa7.json"),
                FIXTURE_F107,
            )
            .expect("write checkpoint");

            let canonical_path = std::fs::canonicalize(temp.path())
                .expect("canonicalize")
                .to_string_lossy()
                .to_string();
            std::fs::create_dir_all(temp.path().join("sub")).expect("create sub");
            let relative_path = format!("{}/sub/..", temp.path().display());

            Ok((temp, canonical_path, relative_path))
        })
        .await
        .expect("set up project");

        let res1 = watch_project(relative_path.clone(), Arc::clone(&sink))
            .await
            .expect("watch project relative");

        assert_eq!(res1.project_path, canonical_path);
        assert_eq!(res1.runs.len(), 1);
        assert_eq!(
            res1.runs[0].run_id,
            "dag_f107f318-ac78-46a2-b8c6-584b4e10eaa7"
        );
        let serialized = serde_json::to_value(&res1).expect("serialize response");
        assert_eq!(
            serialized["projectPath"].as_str(),
            Some(canonical_path.as_str())
        );
        assert!(serialized.get("project_path").is_none());

        let (has_canonical_root, has_relative_root) = {
            let watched = dag_watched_roots()
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            (
                watched.contains(&canonical_path),
                watched.contains(&relative_path),
            )
        };
        assert!(has_canonical_root);
        assert!(!has_relative_root);

        let res2 = watch_project(canonical_path.clone(), Arc::clone(&sink))
            .await
            .expect("watch project canonical");

        assert_eq!(res2.project_path, canonical_path);
        assert_eq!(res2.runs.len(), 1);
        assert!(res1.generation.is_some());
        assert_eq!(res2.generation, res1.generation);
        assert_eq!(
            res2.runs[0].run_id,
            "dag_f107f318-ac78-46a2-b8c6-584b4e10eaa7"
        );
        unwatch_project(&canonical_path);
        let res3 = watch_project(canonical_path.clone(), sink)
            .await
            .expect("rewatch project");
        assert!(res3.generation > res2.generation);
        unwatch_project(&canonical_path);
    }

    #[tokio::test]
    async fn test_dag_unwatch_cancels_active_watcher_and_syncs_roots() {
        let test_key = "test:unwatch:sync".to_string();
        let (gen, cancel_rx) = register_watcher(&test_key).expect("register watcher");
        assert!(!*cancel_rx.borrow());
        assert!(dag_watched_roots().lock().unwrap().contains(&test_key));

        // Attempting duplicate registration fails
        assert!(register_watcher(&test_key).is_none());

        // Unwatch signals cancellation and removes from roots
        unwatch_project(&test_key);
        assert!(*cancel_rx.borrow());
        assert!(!dag_watched_roots().lock().unwrap().contains(&test_key));

        // Old task exiting with stale generation cannot clobber a new watcher
        let (gen2, _) = register_watcher(&test_key).expect("register again");
        assert_ne!(gen, gen2);
        unregister_watcher(&test_key, gen); // stale gen
        assert!(dag_watched_roots().lock().unwrap().contains(&test_key));

        // Correct generation unregisters cleanly
        unregister_watcher(&test_key, gen2);
        assert!(!dag_watched_roots().lock().unwrap().contains(&test_key));
    }
}
