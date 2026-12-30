pub use ferryx_daemon_client::dag::journal::{
    DagAmendRecord, DagBottleneck, DagEdge, DagNodeError, DagNodeRunStats, DagNodeSnapshot,
    DagNodeState, DagResultArtifact, DagRoute, DagRunCounts, DagRunSnapshot, DagRunStatus, DagWave,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

#[derive(Debug, thiserror::Error)]
pub enum DagJournalError {
    #[error("JSON deserialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Wave references unknown node id: {node_id} in wave index {wave_index}")]
    UnknownWaveNode { node_id: String, wave_index: usize },
}

pub type Counts = DagRunCounts;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DagRunSummary {
    pub run_id: String,
    pub run_key: String,
    pub name: String,
    pub status: DagRunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    pub amend_count: usize,
    pub counts: DagRunCounts,
}

impl From<&DagRunSnapshot> for DagRunSummary {
    fn from(s: &DagRunSnapshot) -> Self {
        Self {
            run_id: s.run_id.clone(),
            run_key: s.run_key.clone(),
            name: s.name.clone(),
            status: s.status,
            started_at: s.started_at.clone(),
            completed_at: s.completed_at.clone(),
            updated_at: s.updated_at.clone(),
            amend_count: s.amend_count,
            counts: s.counts,
        }
    }
}

impl From<DagRunSnapshot> for DagRunSummary {
    fn from(s: DagRunSnapshot) -> Self {
        Self::from(&s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DagJournalEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    pub seq: u64,
    #[serde(default, rename = "runId")]
    pub run_id: Option<String>,
    #[serde(default, rename = "nodeId")]
    pub node_id: Option<String>,
    #[serde(default)]
    pub from: Option<DagNodeState>,
    #[serde(default)]
    pub to: Option<DagNodeState>,
    #[serde(default)]
    pub at: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCheckpoint {
    run_id: String,
    run_key: String,
    name: String,
    status: DagRunStatus,
    #[serde(default)]
    root_session_id: Option<String>,
    #[serde(default)]
    parent_session_id: Option<String>,
    #[serde(default)]
    started_at: Option<String>,
    #[serde(default)]
    completed_at: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    amend_count: Option<usize>,
    #[serde(default)]
    amend_history: Option<Vec<DagAmendRecord>>,
    #[serde(default)]
    diagnostics: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    nodes: Vec<DagNodeSnapshot>,
    #[serde(default)]
    edges: Vec<DagEdge>,
    #[serde(default)]
    waves: Vec<DagWave>,
    #[serde(default)]
    critical_path: Vec<String>,
    #[serde(default)]
    bottlenecks: Vec<DagBottleneck>,
}

#[derive(Deserialize)]
struct NodeStateOnly {
    state: DagNodeState,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSummaryCheckpoint {
    run_id: String,
    run_key: String,
    name: String,
    status: DagRunStatus,
    #[serde(default)]
    started_at: Option<String>,
    #[serde(default)]
    completed_at: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    amend_count: Option<usize>,
    #[serde(default)]
    amend_history: Option<Vec<serde::de::IgnoredAny>>,
    #[serde(default)]
    nodes: Vec<NodeStateOnly>,
}

fn derive_counts_from_states(states: impl ExactSizeIterator<Item = DagNodeState>) -> Counts {
    let mut counts = DagRunCounts {
        total: states.len(),
        ..Default::default()
    };
    for state in states {
        match state {
            DagNodeState::Completed => counts.completed += 1,
            DagNodeState::Failed => counts.failed += 1,
            DagNodeState::Cancelled => counts.cancelled += 1,
            DagNodeState::Skipped => counts.skipped += 1,
            DagNodeState::Running => counts.running += 1,
            DagNodeState::Pending
            | DagNodeState::Scheduled
            | DagNodeState::Blocked
            | DagNodeState::Paused
            | DagNodeState::Unknown => {}
        }
    }
    counts
}

pub fn derive_counts(nodes: &[DagNodeSnapshot]) -> Counts {
    derive_counts_from_states(nodes.iter().map(|n| n.state))
}

/// Parses only the summary metadata and node state counts from a checkpoint JSON string,
/// skipping `edges`, `waves`, `diagnostics`, `criticalPath`, `bottlenecks`, and per-node
/// payloads (`prompt`, `runStats`, `resultArtifact`, etc.).
pub fn parse_run_summary(json: &str) -> Result<DagRunSummary, DagJournalError> {
    let raw: RawSummaryCheckpoint = serde_json::from_str(json)?;
    let counts = derive_counts_from_states(raw.nodes.into_iter().map(|n| n.state));
    let amend_count = raw
        .amend_count
        .unwrap_or_else(|| raw.amend_history.as_ref().map_or(0, Vec::len));
    Ok(DagRunSummary {
        run_id: raw.run_id,
        run_key: raw.run_key,
        name: raw.name,
        status: raw.status,
        started_at: raw.started_at,
        completed_at: raw.completed_at,
        updated_at: raw.updated_at,
        amend_count,
        counts,
    })
}

type FileStamp = (u64, Option<SystemTime>);

const MAX_SUMMARY_CACHE_ENTRIES: usize = 2048;

fn summary_cache() -> &'static Mutex<HashMap<PathBuf, (FileStamp, DagRunSummary)>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (FileStamp, DagRunSummary)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn file_stamp(path: &Path) -> std::io::Result<FileStamp> {
    let meta = std::fs::metadata(path)?;
    Ok((meta.len(), meta.modified().ok()))
}

pub fn parse_run_checkpoint(json: &str) -> Result<DagRunSnapshot, DagJournalError> {
    let raw: RawCheckpoint = serde_json::from_str(json)?;
    let node_ids: HashSet<&str> = raw.nodes.iter().map(|n| n.id.as_str()).collect();

    for wave in &raw.waves {
        for node_id in &wave.node_ids {
            if !node_ids.contains(node_id.as_str()) {
                return Err(DagJournalError::UnknownWaveNode {
                    node_id: node_id.clone(),
                    wave_index: wave.index,
                });
            }
        }
    }

    Ok(DagRunSnapshot {
        counts: derive_counts(&raw.nodes),
        amend_count: raw
            .amend_count
            .unwrap_or_else(|| raw.amend_history.as_ref().map_or(0, |h| h.len())),
        amend_history: raw.amend_history,
        diagnostics: raw.diagnostics,
        run_id: raw.run_id,
        run_key: raw.run_key,
        name: raw.name,
        status: raw.status,
        started_at: raw.started_at,
        completed_at: raw.completed_at,
        updated_at: raw.updated_at,
        nodes: raw.nodes,
        edges: raw.edges,
        waves: raw.waves,
        critical_path: raw.critical_path,
        bottlenecks: raw.bottlenecks,
        root_session_id: raw.root_session_id,
        parent_session_id: raw.parent_session_id,
    })
}

pub fn list_run_summaries(dir: &Path) -> Result<Vec<DagRunSummary>, DagJournalError> {
    let runs_dir = dir.join("runs");
    let target_dir = if runs_dir.is_dir() { &runs_dir } else { dir };
    let mut summaries = Vec::new();
    let cache = summary_cache();

    for entry in std::fs::read_dir(target_dir)? {
        let path = entry?.path();
        if path.is_file() && path.extension().is_some_and(|ext| ext == "json") {
            let stamp = file_stamp(&path)?;
            let cached = {
                let guard = cache
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard
                    .get(&path)
                    .filter(|(cached_stamp, _)| *cached_stamp == stamp)
                    .map(|(_, summary)| summary.clone())
            };
            let summary = match cached {
                Some(summary) => summary,
                None => {
                    let content = std::fs::read_to_string(&path)?;
                    let parsed = parse_run_summary(&content)?;
                    let mut guard = cache
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if guard.len() >= MAX_SUMMARY_CACHE_ENTRIES && !guard.contains_key(&path) {
                        guard.clear();
                    }
                    guard.insert(path, (stamp, parsed.clone()));
                    parsed
                }
            };
            summaries.push(summary);
        }
    }

    summaries.sort_by(|a, b| {
        let a_time = a.updated_at.as_deref().unwrap_or("");
        let b_time = b.updated_at.as_deref().unwrap_or("");
        b_time.cmp(a_time)
    });
    Ok(summaries)
}

pub fn parse_events(jsonl: &str) -> Result<Vec<DagJournalEvent>, DagJournalError> {
    let mut events = Vec::new();
    for line in jsonl.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            events.push(serde_json::from_str(trimmed)?);
        }
    }
    Ok(events)
}

#[path = "paths.rs"]
mod paths;
pub use paths::resolve_dag_runs_dir;
