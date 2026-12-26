//! Pure secondary window placement persistence, bounds sanitization, pending session
//! adoptions, and move planning (Tauri-free core of `ipc::window`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::ipc_error::{IpcError, IpcErrorCode};

pub const PRIMARY_WINDOW_LABEL: &str = "main";
pub const SECONDARY_WINDOW_PREFIX: &str = "ws-";

/// File (beside the primary session file) holding the secondary window list.
pub const WINDOWS_FILE_NAME: &str = "windows.json";
/// Env opt-in for restoring secondary windows and the native "New Window" item.
pub const MULTI_WINDOW_ENV: &str = "FERRYX_MULTI_WINDOW";

// Mirrors the `main` window in tauri.conf.json.
pub const WINDOW_TITLE: &str = "Ferryx";
pub const DEFAULT_WIDTH: f64 = 1280.0;
pub const DEFAULT_HEIGHT: f64 = 850.0;
pub const MIN_WIDTH: f64 = 800.0;
pub const MIN_HEIGHT: f64 = 600.0;

/// Coalesces bursts of move/resize events into one write.
pub const SAVE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(400);

/// WebKitGTK and WKWebView tell the page it is hidden when its window is minimized; WebView2 is
/// never told (wry only skips the resize), so the page would keep every timer, retry loop and
/// animation running. On such a platform the app webview is hidden while its window is minimized.
pub const WEBVIEW_REPORTS_MINIMIZE: bool = cfg!(not(target_os = "windows"));

/// Event telling one window to adopt backend sessions moved to it from another window.
/// Payload: [`WindowSessionsAdoptPayload`]. Emitted only to the target window (`emit_to`).
pub const WINDOW_SESSIONS_ADOPT_EVENT: &str = "window_sessions_adopt";

/// True for windows that host the Ferryx shell: `main` or a `ws-` secondary window.
pub fn is_app_window_label(label: &str) -> bool {
    label == PRIMARY_WINDOW_LABEL || label.starts_with(SECONDARY_WINDOW_PREFIX)
}

/// Whether the experimental multi-window restore and menu entry are enabled.
pub fn multi_window_enabled() -> bool {
    multi_window_enabled_from(std::env::var(MULTI_WINDOW_ENV).ok().as_deref())
}

pub fn multi_window_enabled_from(value: Option<&str>) -> bool {
    matches!(value.map(str::trim), Some("1") | Some("true"))
}

/// Requested placement of a new window, in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// One entry of `windows.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedWindow {
    pub label: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl PersistedWindow {
    pub fn bounds(&self) -> WindowBounds {
        WindowBounds {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
        }
    }
}

/// A fresh secondary window label, `ws-<uuid simple>`.
pub fn new_window_label() -> String {
    format!("{SECONDARY_WINDOW_PREFIX}{}", uuid::Uuid::new_v4().simple())
}

/// True for a `ws-` label whose id is non-empty and uses only characters Tauri accepts in labels.
pub fn is_secondary_window_label(label: &str) -> bool {
    label
        .strip_prefix(SECONDARY_WINDOW_PREFIX)
        .is_some_and(|id| {
            !id.is_empty()
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
}

/// Rejects non-finite or empty bounds and clamps the size to the window minimum.
pub fn sanitize_bounds(bounds: WindowBounds) -> Option<WindowBounds> {
    let finite = [bounds.x, bounds.y, bounds.width, bounds.height]
        .iter()
        .all(|value| value.is_finite());
    if !finite || bounds.width <= 0.0 || bounds.height <= 0.0 {
        return None;
    }
    Some(WindowBounds {
        x: bounds.x,
        y: bounds.y,
        width: bounds.width.max(MIN_WIDTH),
        height: bounds.height.max(MIN_HEIGHT),
    })
}

/// Parses `windows.json`. Unreadable content yields an empty list (the file only restores
/// placement, so a damaged file must never block startup); invalid or duplicate entries are
/// dropped and sizes are clamped to the window minimum.
pub fn parse_windows_file(contents: &str) -> Vec<PersistedWindow> {
    let Ok(entries) = serde_json::from_str::<Vec<serde_json::Value>>(contents) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    entries
        .into_iter()
        .filter_map(|entry| serde_json::from_value::<PersistedWindow>(entry).ok())
        .filter(|entry| is_secondary_window_label(&entry.label))
        .filter_map(|entry| {
            let bounds = sanitize_bounds(entry.bounds())?;
            Some(PersistedWindow {
                label: entry.label,
                x: bounds.x,
                y: bounds.y,
                width: bounds.width,
                height: bounds.height,
            })
        })
        .filter(|entry| seen.insert(entry.label.clone()))
        .collect()
}

/// Applies a save pass: live windows replace or append their entry, user-closed windows are
/// removed, and entries of windows that are neither (already torn down by app quit) are kept.
pub fn merge_windows(
    existing: Vec<PersistedWindow>,
    live: &[PersistedWindow],
    closed: &HashSet<String>,
) -> Vec<PersistedWindow> {
    let mut merged: Vec<PersistedWindow> = existing
        .into_iter()
        .filter(|entry| !closed.contains(&entry.label))
        .map(|entry| {
            live.iter()
                .find(|candidate| candidate.label == entry.label)
                .cloned()
                .unwrap_or(entry)
        })
        .collect();
    for entry in live {
        if !closed.contains(&entry.label) && !merged.iter().any(|kept| kept.label == entry.label) {
            merged.push(entry.clone());
        }
    }
    merged
}

/// `windows.json` lives in the directory of the primary session file.
pub fn windows_file_beside(session_path: &Path) -> PathBuf {
    session_path
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join(WINDOWS_FILE_NAME)
}

pub fn read_windows_file(path: &Path) -> Vec<PersistedWindow> {
    match std::fs::read_to_string(path) {
        Ok(contents) => parse_windows_file(&contents),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "Could not read the saved window list");
            Vec::new()
        }
    }
}

static WINDOWS_FILE_LOCK: Mutex<()> = Mutex::new(());
static WINDOWS_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn write_windows_file(
    path: &Path,
    live: &[PersistedWindow],
    closed: &HashSet<String>,
) -> Result<(), IpcError> {
    let _write_guard = WINDOWS_FILE_LOCK.lock();
    let windows = merge_windows(read_windows_file(path), live, closed);
    let io_error = |error: std::io::Error| {
        IpcError::new(
            IpcErrorCode::IoError,
            format!("Failed to write {}: {error}", path.display()),
        )
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(io_error)?;
    }
    let json = serde_json::to_vec_pretty(&windows).map_err(|error| {
        IpcError::internal(format!("Failed to encode the window list: {error}"))
    })?;
    let seq = WINDOWS_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("json.{}.{}.tmp", std::process::id(), seq));
    std::fs::write(&tmp_path, json).map_err(io_error)?;
    std::fs::rename(&tmp_path, path).map_err(|error| {
        let _ = std::fs::remove_file(&tmp_path);
        io_error(error)
    })
}

/// Returns the webview visibility to apply for this window state, or `None` when it is unchanged.
pub fn minimized_visibility_change(
    hidden: &mut HashSet<String>,
    label: &str,
    minimized: bool,
) -> Option<bool> {
    if minimized {
        hidden.insert(label.to_owned()).then_some(false)
    } else {
        hidden.remove(label).then_some(true)
    }
}

/// Live backend sessions a window should adopt as tabs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowSessionsAdoptPayload {
    pub backend_session_ids: Vec<String>,
    /// Make the adopted tab the active one.
    pub activate: bool,
    /// Workspace the tab came from, so a window showing another project can switch to it first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    /// Native attach generation each session last had, so the target can attach with a newer
    /// generation than the source's now-detached binding (older ones are rejected as stale).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attempt_generations: BTreeMap<String, u64>,
}

/// What [`PendingWindowAdoptions::deliver`] decided for a request.
#[derive(Debug, PartialEq, Eq)]
pub enum AdoptionDelivery {
    /// The window is listening: emit the request to it now.
    Emit(WindowSessionsAdoptPayload),
    /// The window has not booted yet: the request waits for its `take`.
    Queued,
}

#[derive(Debug, Default)]
struct PendingAdoptionsInner {
    /// Windows that already pulled their queue, so their event listener is registered.
    booted: HashSet<String>,
    queued: HashMap<String, Vec<WindowSessionsAdoptPayload>>,
}

/// Adoption requests for windows that have not booted yet, keyed by window label.
///
/// A window registers its `window_sessions_adopt` listener first and then calls
/// `cmd_window_take_pending_adoptions`. `take` marks the window booted under the same lock that
/// drains the queue, so a request is either in the drained queue or emitted to a live listener,
/// never lost between the two.
#[derive(Debug, Default)]
pub struct PendingWindowAdoptions {
    inner: Mutex<PendingAdoptionsInner>,
}

impl PendingWindowAdoptions {
    pub fn deliver(&self, label: &str, payload: WindowSessionsAdoptPayload) -> AdoptionDelivery {
        let mut inner = self.inner.lock();
        if inner.booted.contains(label) {
            return AdoptionDelivery::Emit(payload);
        }
        inner
            .queued
            .entry(label.to_string())
            .or_default()
            .push(payload);
        AdoptionDelivery::Queued
    }

    /// Puts back a request whose emit failed; the window is treated as not booted again.
    pub fn requeue(&self, label: &str, payload: WindowSessionsAdoptPayload) {
        let mut inner = self.inner.lock();
        inner.booted.remove(label);
        inner
            .queued
            .entry(label.to_string())
            .or_default()
            .push(payload);
    }

    /// Drains the queued requests of `label` in arrival order and marks the window booted.
    pub fn take(&self, label: &str) -> Vec<WindowSessionsAdoptPayload> {
        let mut inner = self.inner.lock();
        inner.booted.insert(label.to_string());
        inner.queued.remove(label).unwrap_or_default()
    }

    /// Drops everything known about a destroyed window.
    pub fn forget(&self, label: &str) {
        let mut inner = self.inner.lock();
        inner.booted.remove(label);
        inner.queued.remove(label);
    }
}

/// Which of the requested sessions a window may hand over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovePlan {
    pub movable: Vec<String>,
    /// Sessions another window owns; they are left alone.
    pub skipped: Vec<String>,
}

/// Result of `cmd_window_move_sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowMoveOutcome {
    pub target_label: String,
    pub moved: Vec<String>,
    pub skipped: Vec<String>,
    /// True when the target had not booted and the request waits for its first pull.
    pub queued: bool,
}

/// Validates a move request without touching any window or session. A session may leave the
/// calling window only when that window owns it or nobody has recorded an owner yet.
pub fn plan_move_with<F>(
    owner_of: F,
    source_label: &str,
    target_label: Option<&str>,
    backend_session_ids: &[String],
) -> Result<MovePlan, IpcError>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(target) = target_label {
        if !is_app_window_label(target) {
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                format!("{target} is not an app window"),
            ));
        }
        if target == source_label {
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                "The sessions already live in that window",
            ));
        }
    }
    let mut seen = HashSet::new();
    let mut plan = MovePlan {
        movable: Vec::new(),
        skipped: Vec::new(),
    };
    for id in backend_session_ids {
        if id.is_empty() || !seen.insert(id.as_str()) {
            continue;
        }
        match owner_of(id) {
            Some(owner) if owner != source_label => plan.skipped.push(id.clone()),
            _ => plan.movable.push(id.clone()),
        }
    }
    if plan.movable.is_empty() {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "None of the sessions can be moved out of this window",
        ));
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimized_visibility_changes_only_on_transitions() {
        let mut hidden = HashSet::new();
        assert_eq!(
            minimized_visibility_change(&mut hidden, "main", false),
            None
        );
        assert_eq!(
            minimized_visibility_change(&mut hidden, "main", true),
            Some(false)
        );
        assert_eq!(minimized_visibility_change(&mut hidden, "main", true), None);
        assert_eq!(
            minimized_visibility_change(&mut hidden, "ws-1", true),
            Some(false)
        );
        assert_eq!(
            minimized_visibility_change(&mut hidden, "main", false),
            Some(true)
        );
        assert_eq!(
            minimized_visibility_change(&mut hidden, "main", false),
            None
        );
        assert!(hidden.contains("ws-1"));
    }

    #[test]
    fn windows_file_sits_beside_the_primary_session_file() {
        let session = Path::new("/qa/sessions/dev/session_state.json");
        assert_eq!(
            windows_file_beside(session),
            PathBuf::from("/qa/sessions/dev").join(WINDOWS_FILE_NAME)
        );
    }

    fn entry(label: &str, x: f64) -> PersistedWindow {
        PersistedWindow {
            label: label.into(),
            x,
            y: 20.0,
            width: 1000.0,
            height: 700.0,
        }
    }

    #[test]
    fn new_labels_are_valid_unique_secondary_labels() {
        let first = new_window_label();
        let second = new_window_label();
        assert!(is_secondary_window_label(&first), "{first}");
        assert!(is_app_window_label(&first));
        assert_eq!(first.len(), SECONDARY_WINDOW_PREFIX.len() + 32);
        assert_ne!(first, second);
    }

    #[test]
    fn secondary_label_validation() {
        assert!(is_secondary_window_label("ws-test"));
        assert!(is_secondary_window_label("ws-0a1b_2-C"));
        for invalid in ["main", "ws-", "ws-a b", "ws-a/b", "browser-1", "WS-abc", ""] {
            assert!(!is_secondary_window_label(invalid), "{invalid}");
        }
    }

    #[test]
    fn parse_round_trips_written_entries() {
        let windows = vec![entry("ws-a", 10.0), entry("ws-b", -1200.5)];
        let json = serde_json::to_string(&windows).unwrap();
        assert!(json.contains("\"label\":\"ws-a\""));
        assert_eq!(parse_windows_file(&json), windows);
    }

    #[test]
    fn parse_tolerates_damage_and_drops_bad_entries() {
        assert!(parse_windows_file("").is_empty());
        assert!(parse_windows_file("{not json").is_empty());
        assert!(parse_windows_file("{\"label\":\"ws-a\"}").is_empty());
        let parsed = parse_windows_file(
            r#"[
                {"label":"ws-a","x":1,"y":2,"width":300,"height":200},
                {"label":"main","x":0,"y":0,"width":1280,"height":850},
                {"label":"ws-bad","x":0,"y":0,"width":0,"height":850},
                {"label":"ws-missing","x":0,"y":0},
                {"label":"ws-a","x":9,"y":9,"width":900,"height":900},
                "garbage",
                {"label":"ws-b","x":5,"y":6,"width":1300,"height":900,"extra":true}
            ]"#,
        );
        assert_eq!(
            parsed,
            vec![
                PersistedWindow {
                    label: "ws-a".into(),
                    x: 1.0,
                    y: 2.0,
                    width: MIN_WIDTH,
                    height: MIN_HEIGHT,
                },
                PersistedWindow {
                    label: "ws-b".into(),
                    x: 5.0,
                    y: 6.0,
                    width: 1300.0,
                    height: 900.0,
                },
            ]
        );
    }

    #[test]
    fn sanitize_rejects_non_finite_and_empty_bounds() {
        let ok = WindowBounds {
            x: 0.0,
            y: 0.0,
            width: 900.0,
            height: 650.0,
        };
        assert_eq!(sanitize_bounds(ok), Some(ok));
        assert_eq!(sanitize_bounds(WindowBounds { x: f64::NAN, ..ok }), None);
        assert_eq!(
            sanitize_bounds(WindowBounds {
                width: f64::INFINITY,
                ..ok
            }),
            None
        );
        assert_eq!(sanitize_bounds(WindowBounds { height: -1.0, ..ok }), None);
    }

    #[test]
    fn bounds_deserialize_from_camel_case_json() {
        let bounds: WindowBounds =
            serde_json::from_str(r#"{"x":1.5,"y":2,"width":900,"height":700}"#).unwrap();
        assert_eq!(
            bounds,
            WindowBounds {
                x: 1.5,
                y: 2.0,
                width: 900.0,
                height: 700.0,
            }
        );
    }

    #[test]
    fn merge_updates_appends_removes_and_keeps_torn_down_entries() {
        let existing = vec![entry("ws-a", 1.0), entry("ws-b", 2.0), entry("ws-c", 3.0)];
        let live = vec![entry("ws-a", 10.0), entry("ws-d", 4.0)];
        let closed: HashSet<String> = ["ws-b".to_string()].into();
        let merged = merge_windows(existing, &live, &closed);
        assert_eq!(
            merged,
            vec![entry("ws-a", 10.0), entry("ws-c", 3.0), entry("ws-d", 4.0)]
        );
    }

    #[test]
    fn merge_never_resurrects_a_closed_live_window() {
        let closed: HashSet<String> = ["ws-a".to_string()].into();
        assert!(merge_windows(vec![], &[entry("ws-a", 1.0)], &closed).is_empty());
    }

    #[test]
    fn file_round_trip_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join(WINDOWS_FILE_NAME);
        assert!(read_windows_file(&path).is_empty());
        let windows = vec![entry("ws-a", 1.0)];
        write_windows_file(&path, &windows, &HashSet::new()).unwrap();
        assert_eq!(read_windows_file(&path), windows);
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn concurrent_window_writes_merge_updates_and_closed_labels() {
        const WRITERS: usize = 8;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(WINDOWS_FILE_NAME);
        let existing: Vec<_> = (0..WRITERS)
            .map(|index| entry(&format!("ws-old-{index}"), 0.0))
            .collect();
        write_windows_file(&path, &existing, &HashSet::new()).unwrap();
        let start = std::sync::Barrier::new(WRITERS);
        std::thread::scope(|scope| {
            for index in 0..WRITERS {
                let path = &path;
                let start = &start;
                scope.spawn(move || {
                    let closed = HashSet::from([format!("ws-old-{index}")]);
                    let label = format!("ws-live-{index}");
                    start.wait();
                    for round in 0..8 {
                        write_windows_file(path, &[entry(&label, round as f64)], &closed).unwrap();
                        let bytes = std::fs::read(path).unwrap();
                        let saved: Vec<PersistedWindow> = serde_json::from_slice(&bytes).unwrap();
                        assert!(saved.iter().any(|window| window.label == label));
                    }
                });
            }
        });
        let mut saved = read_windows_file(&path);
        saved.sort_by(|a, b| a.label.cmp(&b.label));
        let expected: Vec<_> = (0..WRITERS)
            .map(|index| entry(&format!("ws-live-{index}"), 7.0))
            .collect();
        assert_eq!(saved, expected);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn window_write_cleans_up_temp_file_when_rename_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(WINDOWS_FILE_NAME);
        std::fs::create_dir(&path).unwrap();
        assert!(write_windows_file(&path, &[entry("ws-a", 1.0)], &HashSet::new()).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn multi_window_gate_reads_only_explicit_opt_in() {
        assert!(multi_window_enabled_from(Some("1")));
        assert!(multi_window_enabled_from(Some(" true ")));
        assert!(!multi_window_enabled_from(None));
        assert!(!multi_window_enabled_from(Some("0")));
        assert!(!multi_window_enabled_from(Some("")));
    }

    fn adopt(ids: &[&str]) -> WindowSessionsAdoptPayload {
        WindowSessionsAdoptPayload {
            backend_session_ids: ids.iter().map(|id| id.to_string()).collect(),
            activate: true,
            workspace_id: None,
            attempt_generations: BTreeMap::new(),
        }
    }

    #[test]
    fn pending_adoptions_queue_until_the_window_boots_then_emit_directly() {
        let pending = PendingWindowAdoptions::default();
        assert_eq!(
            pending.deliver("ws-a", adopt(&["s1"])),
            AdoptionDelivery::Queued
        );
        assert_eq!(
            pending.deliver("ws-a", adopt(&["s2"])),
            AdoptionDelivery::Queued
        );
        // Another window's queue is independent.
        assert_eq!(
            pending.deliver("ws-b", adopt(&["s3"])),
            AdoptionDelivery::Queued
        );

        assert_eq!(pending.take("ws-a"), vec![adopt(&["s1"]), adopt(&["s2"])]);
        assert!(
            pending.take("ws-a").is_empty(),
            "each request is delivered once"
        );
        assert_eq!(
            pending.deliver("ws-a", adopt(&["s4"])),
            AdoptionDelivery::Emit(adopt(&["s4"]))
        );
        assert_eq!(pending.take("ws-b"), vec![adopt(&["s3"])]);
    }

    #[test]
    fn requeue_and_forget_reset_a_window() {
        let pending = PendingWindowAdoptions::default();
        assert!(pending.take("ws-a").is_empty());
        pending.requeue("ws-a", adopt(&["s1"]));
        assert_eq!(
            pending.deliver("ws-a", adopt(&["s2"])),
            AdoptionDelivery::Queued
        );
        pending.forget("ws-a");
        assert!(
            pending.take("ws-a").is_empty(),
            "a destroyed window keeps no queue"
        );
        assert_eq!(
            pending.deliver("ws-a", adopt(&["s3"])),
            AdoptionDelivery::Emit(adopt(&["s3"])),
            "take after forget booted it again"
        );
        pending.forget("ws-a");
        assert_eq!(
            pending.deliver("ws-a", adopt(&["s4"])),
            AdoptionDelivery::Queued
        );
    }

    #[test]
    fn adopt_payload_serializes_camel_case_without_an_empty_workspace() {
        let json = serde_json::to_value(adopt(&["s1"])).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "backendSessionIds": ["s1"], "activate": true })
        );
        let with_workspace = WindowSessionsAdoptPayload {
            workspace_id: Some("w1".into()),
            ..adopt(&["s1"])
        };
        assert_eq!(
            serde_json::to_value(with_workspace).unwrap()["workspaceId"],
            "w1"
        );
    }

    #[test]
    fn plan_move_keeps_owned_and_unowned_sessions_and_skips_foreign_ones() {
        let owners = HashMap::from([
            ("mine".to_string(), "main".to_string()),
            ("theirs".to_string(), "ws-other".to_string()),
        ]);
        let ids: Vec<String> = ["mine", "unowned", "theirs", "mine", ""]
            .iter()
            .map(|id| id.to_string())
            .collect();
        let plan = plan_move_with(|id| owners.get(id).cloned(), "main", Some("ws-test"), &ids)
            .unwrap();
        assert_eq!(plan.movable, vec!["mine", "unowned"]);
        assert_eq!(plan.skipped, vec!["theirs"]);
    }

    #[test]
    fn plan_move_rejects_bad_targets_and_empty_plans() {
        let owners = HashMap::from([("theirs".to_string(), "ws-other".to_string())]);
        let owner_of = |id: &str| owners.get(id).cloned();
        let ids = vec!["s1".to_string()];
        assert!(plan_move_with(owner_of, "main", Some("browser-1"), &ids).is_err());
        assert!(plan_move_with(owner_of, "main", Some("main"), &ids).is_err());
        assert!(plan_move_with(owner_of, "main", None, &["theirs".to_string()]).is_err());
        assert!(plan_move_with(owner_of, "main", None, &[]).is_err());
        assert!(plan_move_with(owner_of, "main", None, &ids).is_ok());
    }
}
