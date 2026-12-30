use crate::ipc::{run_blocking, IpcError, IpcErrorCode};
use crate::session::{
    clear_preserved_session, clear_session_from_path, load_session_from_path,
    load_session_reporting_corruption, save_session_to_path, session_path_for_window,
    PersistedWorkspaceSession, PRIMARY_SESSION_WINDOW_LABEL,
};
use ferryx_foundation::window_layout::{
    is_secondary_window_label, multi_window_enabled, read_windows_file, windows_file_beside,
};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tauri::{AppHandle, Emitter, Manager, Runtime, Window};

/// The UI session file: `FERRYX_SESSION_DIR`, else the `FERRYX_DATA_DIR` isolation root (one
/// file for dev and release, as the root is already per run), else the app data dir with its
/// release/dev split. `app_dir` is only called in the last case.
fn session_file_path<E>(
    session_override: Option<PathBuf>,
    data_env: Option<&OsStr>,
    is_dev: bool,
    app_dir: impl FnOnce() -> Result<PathBuf, E>,
) -> Result<PathBuf, E> {
    let env_dir = session_override.or_else(|| crate::browser::data_paths::isolated_root(data_env));
    if env_dir.is_some() {
        return Ok(crate::daemon::server::resolve_session_path(
            env_dir.as_deref(),
            is_dev,
            Path::new(""),
            Path::new(""),
        ));
    }
    let app_dir = app_dir()?;
    Ok(crate::daemon::server::resolve_session_path(
        None,
        is_dev,
        &app_dir.join("session_state.json"),
        &app_dir.join("dev").join("session_state.json"),
    ))
}

/// Today's single-window session file. The primary window keeps exactly this path.
pub(crate) fn get_session_file_path<R: Runtime>(app: &AppHandle<R>) -> Result<PathBuf, IpcError> {
    session_file_path(
        crate::daemon::server::session_dir_override(),
        std::env::var_os("FERRYX_DATA_DIR").as_deref(),
        crate::daemon::server::is_dev_runtime(),
        || {
            app.path().app_data_dir().map_err(|e| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("Failed to resolve app data dir: {}", e),
                )
            })
        },
    )
}

/// The session file owned by `label`: "main" keeps today's path, "ws-<id>" maps to
/// `session-ws-<id>.json` in the same directory. Any other label is rejected.
pub(crate) fn get_window_session_file_path<R: Runtime>(
    app: &AppHandle<R>,
    label: &str,
) -> Result<PathBuf, IpcError> {
    let primary = get_session_file_path(app)?;
    session_path_for_window(&primary, label)
}

/// Pure helper so unit tests can assert that isolated `--demo` mode never persists or clears
/// real `session_state.json` files.
pub(crate) fn should_skip_session_write(demo: bool) -> bool {
    demo
}

#[tauri::command]
pub async fn cmd_session_save<R: Runtime>(
    app: AppHandle<R>,
    window: Window<R>,
    session: PersistedWorkspaceSession,
) -> Result<(), IpcError> {
    if should_skip_session_write(
        app.try_state::<crate::DemoModeState>()
            .map(|state| state.is_demo())
            .unwrap_or(false),
    ) {
        return Ok(());
    }
    let path = get_window_session_file_path(&app, window.label())?;
    // The entry point takes the gate itself; wrapping it again here would only add a second
    // (reentrant, but panicking) admission on the same key.
    run_blocking(move || save_session_to_path(&path, &session)).await
}

/// Emitted to the window whose session file could not be parsed, so the UI can say where the
/// quarantined copy went. The payload is the backup path as a string.
pub const SESSION_CORRUPTED_EVENT: &str = "session_corrupted";

#[tauri::command]
pub async fn cmd_session_load<R: Runtime>(
    app: AppHandle<R>,
    window: Window<R>,
) -> Result<Option<PersistedWorkspaceSession>, IpcError> {
    if should_skip_session_write(
        app.try_state::<crate::DemoModeState>()
            .map(|state| state.is_demo())
            .unwrap_or(false),
    ) {
        return Ok(None);
    }
    let path = get_window_session_file_path(&app, window.label())?;
    let (session, quarantined) =
        run_blocking(move || load_session_reporting_corruption(&path)).await?;
    if let Some(backup) = quarantined {
        // The layout could not be read and was preserved at `backup`. Tell the person where it
        // went instead of silently booting an empty window.
        let _ = app.emit_to(
            window.label(),
            SESSION_CORRUPTED_EVENT,
            backup.to_string_lossy().to_string(),
        );
    }
    Ok(session)
}

#[tauri::command]
pub async fn cmd_session_clear<R: Runtime>(
    app: AppHandle<R>,
    window: Window<R>,
) -> Result<(), IpcError> {
    if should_skip_session_write(
        app.try_state::<crate::DemoModeState>()
            .map(|state| state.is_demo())
            .unwrap_or(false),
    ) {
        return Ok(());
    }
    let path = get_window_session_file_path(&app, window.label())?;
    run_blocking(move || clear_session_from_path(&path)).await
}

/// Copies one window's session file onto another's so a newly opened window boots with exactly
/// the source window's projects, workspace, tabs and split layout. Live PTY sessions are handed
/// over separately (`cmd_window_move_sessions`); nothing here spawns, closes or kills anything.
pub(crate) async fn clone_window_session<R: Runtime>(
    app: &AppHandle<R>,
    source_label: &str,
    target_label: &str,
) -> Result<(), IpcError> {
    if should_skip_session_write(
        app.try_state::<crate::DemoModeState>()
            .map(|state| state.is_demo())
            .unwrap_or(false),
    ) {
        return Ok(());
    }
    let source = get_window_session_file_path(app, source_label)?;
    let target = get_window_session_file_path(app, target_label)?;
    run_blocking(move || clone_session_file(&source, &target)).await
}

fn clone_session_file(source: &Path, target: &Path) -> Result<(), IpcError> {
    // Both entry points take their own gate, so the pair cannot deadlock on a shared key and
    // neither runs unprotected.
    let loaded = load_session_from_path(source)?;
    let Some(session) = loaded else {
        return Ok(());
    };
    save_session_to_path(target, &session)
}

/// The secondary windows that have a session file beside `primary` and are not in `kept`.
fn closed_window_labels(primary: &Path, kept: &HashSet<String>) -> Result<Vec<String>, IpcError> {
    let failed = |error: std::io::Error| {
        IpcError::new(
            IpcErrorCode::IoError,
            format!("Failed to list the window sessions: {error}"),
        )
    };
    let directory = primary
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(failed(error)),
    };
    let mut labels = Vec::new();
    for entry in entries {
        let name = entry.map_err(failed)?.file_name();
        let label = name
            .to_str()
            .and_then(|name| name.strip_prefix("session-")?.strip_suffix(".json"));
        if let Some(label) = label {
            if is_secondary_window_label(label) && !kept.contains(label) {
                labels.push(label.to_string());
            }
        }
    }
    labels.sort();
    Ok(labels)
}

/// Secondary windows the person closed while this app ran.
fn user_closed() -> &'static Mutex<HashSet<String>> {
    static CLOSED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    CLOSED.get_or_init(Default::default)
}

/// Closed windows' files that a window was given while this app ran.
fn looked_at() -> &'static Mutex<HashSet<String>> {
    static LOOKED_AT: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    LOOKED_AT.get_or_init(Default::default)
}

/// Whether `label`'s file may name panes closed since it was written: always, except at the first
/// look after its window closed.
fn must_ask_owners(looked_at: &mut HashSet<String>, label: &str, closed_now: bool) -> bool {
    !looked_at.insert(label.to_string()) || !closed_now
}

/// Set in a closed window's file, so that a later start can tell it from the files older versions
/// left behind, whose sleeping panes were given up long ago.
const CLOSED_BY_USER_KEY: &str = "closedByUser";

/// Reads a claimed file once, so that an unreadable one is moved aside and its new path returned,
/// and marks a readable one if `mark` is set.
fn prepare_closed_window_file(path: &Path, mark: bool) -> Result<Option<PathBuf>, IpcError> {
    let (session, kept_at) = load_session_reporting_corruption(path)?;
    if let Some(kept_at) = &kept_at {
        // The loader only copies: a window saves over its own file. Nobody saves this one again, so
        // left in place it would be claimed and announced at every start.
        if let Err(error) = clear_preserved_session(path, kept_at) {
            tracing::warn!(?error, path = %path.display(), "Could not remove a damaged window file");
        }
    }
    if let Some(mut session) = session.filter(|_| mark) {
        session
            .extra
            .insert(CLOSED_BY_USER_KEY.to_string(), true.into());
        save_session_to_path(path, &session)?;
    }
    Ok(kept_at)
}

/// Which window takes over each closed window's file (file label, then window label).
fn claims() -> &'static Mutex<HashMap<String, String>> {
    static CLAIMS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CLAIMS.get_or_init(Default::default)
}

pub(crate) fn note_window_closed_by_user(label: &str) {
    user_closed().lock().insert(label.to_string());
}

/// Reserves `label`'s file for `claimant`, so that no other window takes it while that one is open.
pub(crate) fn assign_window_session(label: &str, claimant: &str) {
    claims()
        .lock()
        .insert(label.to_string(), claimant.to_string());
}

pub(crate) fn release_window_session(label: &str) {
    claims().lock().remove(label);
}

/// Claims for `caller` every waiting file that no other open window holds.
fn claim_waiting(
    claims: &mut HashMap<String, String>,
    waiting: Vec<String>,
    caller: &str,
    open: &HashSet<String>,
) -> Vec<String> {
    waiting
        .into_iter()
        .filter(|label| {
            let free = claims
                .get(label)
                .is_none_or(|owner| owner == caller || !open.contains(owner));
            if free {
                claims.insert(label.clone(), caller.to_string());
            }
            free
        })
        .collect()
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClosedWindowSession {
    label: String,
    /// Closed by the person while this app ran, not found left over from an earlier run.
    closed_now: bool,
    /// The file alone does not tell which of its panes are still open.
    ask_owners: bool,
    /// Where the file was kept when it could not be read.
    kept_at: Option<String>,
}

/// Claims for the calling window the session files of closed secondary windows: those that are not
/// open and are not on the list that multi-window restore reopens.
#[tauri::command]
pub async fn cmd_session_claim_closed_windows<R: Runtime>(
    app: AppHandle<R>,
    window: Window<R>,
) -> Result<Vec<ClosedWindowSession>, IpcError> {
    if should_skip_session_write(
        app.try_state::<crate::DemoModeState>()
            .map(|state| state.is_demo())
            .unwrap_or(false),
    ) {
        return Ok(Vec::new());
    }
    let primary = get_session_file_path(&app)?;
    let closed = user_closed().lock().clone();
    // A window being closed is still listed for a moment.
    let open: HashSet<String> = crate::ipc::window::app_window_labels(&app)
        .into_iter()
        .filter(|label| !closed.contains(label))
        .collect();
    let caller = window.label().to_string();
    run_blocking(move || {
        let mut kept = open.clone();
        if multi_window_enabled() {
            // The saved list is written late, so it may still name a window just closed.
            let saved = read_windows_file(&windows_file_beside(&primary));
            kept.extend(
                saved
                    .into_iter()
                    .map(|window| window.label)
                    .filter(|label| !closed.contains(label)),
            );
        }
        let waiting = closed_window_labels(&primary, &kept)?;
        // Its own statement: the lock must not be held while the files below are read and written.
        let claimed = claim_waiting(&mut claims().lock(), waiting, &caller, &open);
        Ok(claimed
            .into_iter()
            .map(|label| {
                let closed_now = closed.contains(&label);
                let ask_owners = must_ask_owners(&mut looked_at().lock(), &label, closed_now);
                // Marked before anything can wait: the app may quit while a project is undecided.
                let kept_at = session_path_for_window(&primary, &label)
                    .and_then(|path| prepare_closed_window_file(&path, !ask_owners))
                    .unwrap_or_else(|error| {
                        tracing::warn!(?error, %label, "Could not prepare a closed window's file");
                        None
                    });
                ClosedWindowSession {
                    closed_now,
                    ask_owners,
                    kept_at: kept_at.map(|path| path.to_string_lossy().into_owned()),
                    label,
                }
            })
            .collect())
    })
    .await
}

/// Reads a closed secondary window's session file, so that another window can take over its panes.
#[tauri::command]
pub async fn cmd_session_load_closed_window<R: Runtime>(
    app: AppHandle<R>,
    label: String,
) -> Result<Option<PersistedWorkspaceSession>, IpcError> {
    if should_skip_session_write(
        app.try_state::<crate::DemoModeState>()
            .map(|state| state.is_demo())
            .unwrap_or(false),
    ) {
        return Ok(None);
    }
    let path = get_window_session_file_path(&app, &label)?;
    run_blocking(move || load_session_from_path(&path)).await
}

/// Removes from a closed window's file every workspace not in `keep`, and the file with the last.
fn discard_moved_workspaces(path: &Path, keep: &[String]) -> Result<(), IpcError> {
    if !keep.is_empty() {
        if let Some(mut session) = load_session_from_path(path)? {
            session.workspaces.retain(|id, _| keep.contains(id));
            if !session.workspaces.is_empty() {
                return save_session_to_path(path, &session);
            }
        }
    }
    clear_session_from_path(path)
}

/// Deletes a closed secondary window's session file after its panes moved to another
/// window; the workspaces in `keep` still wait and stay in it. The primary window's file is never
/// discarded through this path.
#[tauri::command]
pub async fn cmd_session_discard_window<R: Runtime>(
    app: AppHandle<R>,
    label: String,
    keep: Vec<String>,
) -> Result<(), IpcError> {
    if should_skip_session_write(
        app.try_state::<crate::DemoModeState>()
            .map(|state| state.is_demo())
            .unwrap_or(false),
    ) {
        return Ok(());
    }
    if label == PRIMARY_SESSION_WINDOW_LABEL {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "The primary window session cannot be discarded",
        ));
    }
    let path = get_window_session_file_path(&app, &label)?;
    run_blocking(move || discard_moved_workspaces(&path, &keep)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{PersistedLayout, PersistedTab, PersistedWorkspace};
    use std::ffi::OsStr;
    use std::path::PathBuf;
    use tempfile::tempdir;

    #[test]
    fn only_window_files_that_are_not_kept_are_listed_as_closed() {
        let dir = tempdir().expect("temp dir");
        for name in [
            "session_state.json",
            "session-ws-gone.json",
            "session-ws-open.json",
            "session-ws-gone.json.lock",
            "session-ws-gone.json.corrupted",
            "windows.json",
        ] {
            std::fs::write(dir.path().join(name), "{}").expect("write");
        }
        let kept = HashSet::from(["ws-open".to_string()]);
        assert_eq!(
            closed_window_labels(&dir.path().join("session_state.json"), &kept).expect("list"),
            vec!["ws-gone"]
        );
    }

    #[test]
    fn a_closed_windows_file_goes_to_one_open_window() {
        let mut claims = HashMap::new();
        let open = HashSet::from(["main".to_string(), "ws-b".to_string()]);
        let waiting = || vec!["ws-gone".to_string()];
        assert_eq!(
            claim_waiting(&mut claims, waiting(), "ws-b", &open),
            waiting()
        );
        assert!(claim_waiting(&mut claims, waiting(), "main", &open).is_empty());
        assert_eq!(
            claim_waiting(&mut claims, waiting(), "ws-b", &open),
            waiting()
        );
        // The claimant closed before it was done.
        let open = HashSet::from(["main".to_string()]);
        assert_eq!(
            claim_waiting(&mut claims, waiting(), "main", &open),
            waiting()
        );
    }

    #[test]
    fn a_closed_windows_file_is_trusted_only_at_the_first_look() {
        let mut looked_at = HashSet::new();
        assert!(!must_ask_owners(&mut looked_at, "ws-gone", true));
        assert!(must_ask_owners(&mut looked_at, "ws-gone", true));
        assert!(must_ask_owners(&mut looked_at, "ws-old", false));
    }

    #[test]
    fn discarding_moved_workspaces_keeps_the_waiting_ones_on_disk() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("session-ws-gone.json");
        let workspace = |id: &str| {
            let workspace = PersistedWorkspace {
                workspace_id: id.into(),
                repo_root: PathBuf::from("/repo"),
                ..Default::default()
            };
            (id.to_string(), workspace)
        };
        let mut session = PersistedWorkspaceSession {
            version: 3,
            timestamp: 42,
            active_workspace_id: "moved".into(),
            workspaces: HashMap::from([workspace("moved"), workspace("waiting")]),
            extra: HashMap::new(),
        };
        save_session_to_path(&path, &session).unwrap();
        assert_eq!(prepare_closed_window_file(&path, true).unwrap(), None);
        session
            .extra
            .insert(CLOSED_BY_USER_KEY.to_string(), true.into());

        discard_moved_workspaces(&path, &["waiting".to_string()]).unwrap();
        session.workspaces.remove("moved");
        assert_eq!(load_session_from_path(&path).unwrap(), Some(session));

        discard_moved_workspaces(&path, &[]).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn an_unreadable_closed_windows_file_says_where_it_was_kept() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("session-ws-gone.json");
        std::fs::write(&path, "not json").unwrap();

        let kept_at = prepare_closed_window_file(&path, true).unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(kept_at).unwrap(), "not json");
        assert!(!path.exists());
        assert_eq!(prepare_closed_window_file(&path, true).unwrap(), None);
    }

    /// An app data dir that must not be consulted.
    fn no_app_dir() -> Result<PathBuf, ()> {
        Err(())
    }

    #[test]
    fn data_dir_alone_isolates_the_session_file_in_dev_and_release() {
        let data = Some(OsStr::new("/qa/data"));
        for is_dev in [false, true] {
            assert_eq!(
                session_file_path(None, data, is_dev, no_app_dir),
                Ok(PathBuf::from("/qa/data/session_state.json"))
            );
        }
    }

    #[test]
    fn session_dir_wins_over_data_dir() {
        assert_eq!(
            session_file_path(
                Some(PathBuf::from("/qa/session")),
                Some(OsStr::new("/qa/data")),
                true,
                no_app_dir
            ),
            Ok(PathBuf::from("/qa/session/session_state.json"))
        );
    }

    #[test]
    fn without_overrides_the_app_data_dir_paths_are_unchanged() {
        let app = || Ok::<_, ()>(PathBuf::from("/app"));
        for data in [None, Some(OsStr::new(""))] {
            assert_eq!(
                session_file_path(None, data, false, app),
                Ok(PathBuf::from("/app/session_state.json"))
            );
            assert_eq!(
                session_file_path(None, data, true, app),
                Ok(PathBuf::from("/app/dev/session_state.json"))
            );
        }
    }

    #[test]
    fn clone_session_file_copies_the_complete_workspace_layout() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("session_state.json");
        let target = session_path_for_window(&source, "ws-clone").unwrap();
        let mut workspace = PersistedWorkspace {
            workspace_id: "alpha".into(),
            repo_root: PathBuf::from("/repo"),
            ..Default::default()
        };
        workspace.layout = PersistedLayout {
            tabs: vec![PersistedTab {
                id: "tab-agent".into(),
                label: "Agent".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let original = PersistedWorkspaceSession {
            version: 3,
            timestamp: 42,
            active_workspace_id: "alpha".into(),
            workspaces: HashMap::from([("alpha".into(), workspace)]),
            extra: HashMap::new(),
        };
        save_session_to_path(&source, &original).unwrap();

        clone_session_file(&source, &target).unwrap();

        assert_eq!(load_session_from_path(&target).unwrap(), Some(original));
        assert!(source.exists());
    }

    #[test]
    fn clone_session_file_without_a_source_leaves_the_target_empty() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("session_state.json");
        let target = session_path_for_window(&source, "ws-clone").unwrap();

        clone_session_file(&source, &target).unwrap();

        assert!(!target.exists());
    }

    #[test]
    fn demo_mode_skips_session_save_and_clear_writes() {
        assert!(should_skip_session_write(true));
        assert!(!should_skip_session_write(false));
    }
}
