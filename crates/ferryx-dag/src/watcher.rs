use crate::journal::{parse_run_checkpoint, resolve_dag_runs_dir, DagRunSnapshot};
use notify::{Config, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::sync::{mpsc::Sender, Notify};

type TaggedSink = Sender<(String, DagRunSnapshot)>;
/// Last observed (len, mtime) of a checkpoint that parsed cleanly.
type FileStamp = (u64, Option<std::time::SystemTime>);
use tokio::time::sleep;

const POLL_BACKOFF_STEPS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(15),
];

#[derive(Default)]
struct ScanState {
    cache: HashMap<String, DagRunSnapshot>,
    stamps: HashMap<PathBuf, FileStamp>,
    path_run_ids: HashMap<PathBuf, String>,
    resolved_runs_dir: Option<PathBuf>,
}

fn resolve_target_dir_sync(root: &Path, cached: &mut Option<PathBuf>) -> Option<PathBuf> {
    if let Some(dir) = cached.as_ref() {
        if dir.is_dir() {
            return Some(dir.clone());
        }
    }
    let normalized = ferryx_foundation::util::normalize_process_cwd(root);
    let runs_dir = resolve_dag_runs_dir(&normalized);
    if runs_dir.is_dir() {
        *cached = Some(runs_dir.clone());
        return Some(runs_dir);
    }
    if normalized.is_dir()
        && (normalized.join("runs").is_dir()
            || normalized.ends_with(".omo/senpi-task/dag")
            || normalized.ends_with("dag"))
    {
        *cached = Some(normalized.clone());
        return Some(normalized);
    }
    *cached = None;
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchSignal {
    Changed,
}

fn resolve_watch_target_sync(root: &Path) -> PathBuf {
    let base = ferryx_foundation::util::normalize_process_cwd(root);
    let nested = base.join(".omo").join("senpi-task").join("dag");
    // Only journal directories are watched. Falling back to the project root would arm a
    // recursive watch over an entire source tree for every session root we track.
    if nested.exists() {
        nested
    } else if base.join("runs").exists()
        || base.ends_with(Path::new(".omo").join("senpi-task").join("dag"))
        || base.ends_with("dag")
    {
        base
    } else {
        let runs_dir = resolve_dag_runs_dir(&base);
        runs_dir.parent().map(Path::to_path_buf).unwrap_or(runs_dir)
    }
}

fn create_watcher(
    watch_target: &Path,
    notify_tx: &tokio::sync::mpsc::Sender<WatchSignal>,
    lost_flag: &Arc<AtomicBool>,
    lost_notify: &Arc<Notify>,
) -> Option<RecommendedWatcher> {
    if !watch_target.exists() {
        return None;
    }
    let tx_clone = notify_tx.clone();
    let lost_flag = Arc::clone(lost_flag);
    let lost_notify = Arc::clone(lost_notify);
    // Noise is judged below the watch target only. Judging the whole path let an ancestor named
    // like a noisy directory (a project under `~/.cache`, `dist` or `target`) silence every event
    // the armed watch delivered, and an armed watch never falls back to polling.
    let target = ferryx_foundation::util::normalize_process_cwd(watch_target);
    let canonical_target = std::fs::canonicalize(watch_target)
        .ok()
        .map(|p| ferryx_foundation::util::normalize_process_cwd(&p));
    let mut watcher = RecommendedWatcher::new(
        move |res: Result<notify::Event, notify::Error>| match res {
            Ok(event) => {
                // If the watched root itself was removed or renamed away (e.g. Linux inotify
                // IN_IGNORED or Windows ReadDirectoryChangesW teardown), signal watch loss through
                // the dedicated atomic/Notify pair so a burst of >64 Changed events can never drop
                // watch loss.
                let touches_root = event.paths.iter().any(|p| {
                    ferryx_foundation::util::paths_equivalent(p, &target)
                        || canonical_target
                            .as_deref()
                            .is_some_and(|c| ferryx_foundation::util::paths_equivalent(p, c))
                });
                let root_removed = matches!(event.kind, notify::EventKind::Remove(_))
                    || (matches!(
                        event.kind,
                        notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
                    ) && !target.exists());
                if touches_root && root_removed {
                    lost_flag.store(true, Ordering::Release);
                    lost_notify.notify_one();
                    return;
                }
                let is_noisy = event.paths.iter().any(|p| {
                    let norm_p = ferryx_foundation::util::normalize_process_cwd(p);
                    let below = norm_p
                        .strip_prefix(&target)
                        .ok()
                        .or_else(|| {
                            canonical_target
                                .as_deref()
                                .and_then(|canonical| norm_p.strip_prefix(canonical).ok())
                        })
                        .unwrap_or(&norm_p);
                    below.components().any(|c| {
                        let s = c.as_os_str();
                        s == "node_modules"
                            || s == "target"
                            || s == ".git"
                            || s == "dist"
                            || s == ".cache"
                    })
                });
                if !is_noisy {
                    let _ = tx_clone.try_send(WatchSignal::Changed);
                }
            }
            Err(_) => {
                lost_flag.store(true, Ordering::Release);
                lost_notify.notify_one();
            }
        },
        Config::default(),
    )
    .ok()?;
    watcher
        .watch(watch_target, RecursiveMode::Recursive)
        .ok()
        .map(|()| watcher)
}

#[derive(Clone, Default)]
struct WatcherHooks {
    #[cfg(test)]
    events: Option<tokio::sync::mpsc::UnboundedSender<&'static str>>,
    #[cfg(test)]
    scan: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

impl WatcherHooks {
    fn event(&self, _event: &'static str) {
        #[cfg(test)]
        if let Some(events) = &self.events {
            let _ = events.send(_event);
        }
    }

    fn scanning(&self) {
        #[cfg(test)]
        if let Some(scan) = &self.scan {
            scan();
        }
    }
}

/// Returns `(sink_still_open, runs_dir_present)`.
async fn scan_and_emit(
    project_path: &str,
    root: &Path,
    state: &mut ScanState,
    sink: &TaggedSink,
    hooks: &WatcherHooks,
) -> (bool, bool) {
    // Path resolution, directory walk, file reads and JSON parses all run on a blocking
    // thread. Doing them inline occupied a Tokio worker for the whole scan -- which stalls
    // other tasks on that worker and stalls the entire runtime on a current-thread executor.
    // Only the sink sends stay on the async side.
    let root_owned = root.to_path_buf();
    let scan_hooks = hooks.clone();
    let prior_stamps = std::mem::take(&mut state.stamps);
    let prior_run_ids = std::mem::take(&mut state.path_run_ids);
    let mut cached_dir = state.resolved_runs_dir.clone();

    let (snapshots, next_stamps, next_run_ids, next_dir, dir_present) =
        match ferryx_foundation::task::spawn_blocking(move || {
            // The scan observation point belongs INSIDE the blocking closure: the whole
            // point is that resolution, walk, reads and parses happen off the async worker.
            scan_hooks.scanning();
            let Some(scan_dir) = resolve_target_dir_sync(&root_owned, &mut cached_dir) else {
                return (Vec::new(), HashMap::new(), HashMap::new(), None, false);
            };
            let mut collected: Vec<DagRunSnapshot> = Vec::new();
            let mut next_stamps: HashMap<PathBuf, FileStamp> = HashMap::new();
            let mut next_run_ids: HashMap<PathBuf, String> = HashMap::new();
            let entries = match std::fs::read_dir(&scan_dir) {
                Ok(e) => e,
                Err(_) => return (collected, next_stamps, next_run_ids, None, false),
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() || path.extension().is_none_or(|ext| ext != "json") {
                    continue;
                }
                let meta = std::fs::metadata(&path).ok();
                let stamp = meta.as_ref().map(|m| (m.len(), m.modified().ok()));
                // Unchanged since the last clean parse: its snapshot is already cached.
                if let Some(stamp) = stamp {
                    if prior_stamps.get(&path) == Some(&stamp) {
                        if let Some(run_id) = prior_run_ids.get(&path) {
                            next_run_ids.insert(path.clone(), run_id.clone());
                        }
                        next_stamps.insert(path, stamp);
                        continue;
                    }
                }
                // A checkpoint can be observed mid-write; only a recently modified file
                // is retried briefly, and it is not stamped so the next scan re-parses it.
                let recent = stamp
                    .and_then(|(_, mtime)| mtime)
                    .and_then(|mtime| mtime.elapsed().ok())
                    .is_none_or(|age| age < Duration::from_secs(2));
                let attempts = if recent { 3 } else { 1 };
                for attempt in 0..attempts {
                    if let Ok(content) = std::fs::read_to_string(&path) {
                        if let Ok(snapshot) = parse_run_checkpoint(&content) {
                            next_run_ids.insert(path.clone(), snapshot.run_id.clone());
                            collected.push(snapshot);
                            if let (Some(stamp), false) = (stamp, recent) {
                                next_stamps.insert(path.clone(), stamp);
                            }
                            break;
                        }
                    }
                    if attempt + 1 < attempts {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
            }
            (collected, next_stamps, next_run_ids, Some(scan_dir), true)
        })
        .await
        {
            Ok(result) => result,
            Err(_) => return (true, state.resolved_runs_dir.is_some()),
        };

    state.stamps = next_stamps;
    state.path_run_ids = next_run_ids;
    state.resolved_runs_dir = next_dir;

    // Prune cache entries whose checkpoint files are no longer present on disk.
    if !dir_present {
        state.cache.clear();
    } else {
        let live_ids: HashSet<&str> = state.path_run_ids.values().map(String::as_str).collect();
        state
            .cache
            .retain(|run_id, _| live_ids.contains(run_id.as_str()));
    }

    for snapshot in snapshots {
        let is_updated = match state.cache.get(&snapshot.run_id) {
            Some(prev) => prev != &snapshot,
            None => true,
        };
        if is_updated {
            state
                .cache
                .insert(snapshot.run_id.clone(), snapshot.clone());
            if sink
                .send((project_path.to_string(), snapshot))
                .await
                .is_err()
            {
                return (false, dir_present);
            }
        }
    }
    (true, dir_present)
}

async fn run_watcher_loop(project_path: String, root: PathBuf, sink: TaggedSink) {
    run_watcher_loop_observed(project_path, root, sink, WatcherHooks::default(), None).await;
}

async fn run_watcher_loop_observed(
    project_path: String,
    root: PathBuf,
    sink: TaggedSink,
    hooks: WatcherHooks,
    mut lose_watch: Option<tokio::sync::oneshot::Receiver<()>>,
) {
    let mut state = ScanState::default();
    let (notify_tx, mut notify_rx) = tokio::sync::mpsc::channel(64);

    let root_for_target = root.clone();
    let mut watch_target = ferryx_foundation::task::spawn_blocking(move || {
        resolve_watch_target_sync(&root_for_target)
    })
    .await
    .unwrap_or_else(|_| root.clone());

    // Hydrate before arming: starting a filesystem watch can stall for seconds on a loaded
    // host, and the current inventory must not wait on it.
    let (open, _) = scan_and_emit(&project_path, &root, &mut state, &sink, &hooks).await;
    if !open {
        return;
    }

    let watch_lost_flag = Arc::new(AtomicBool::new(false));
    let watch_lost_notify = Arc::new(Notify::new());
    let mut _watcher_guard = create_watcher(
        &watch_target,
        &notify_tx,
        &watch_lost_flag,
        &watch_lost_notify,
    );
    let mut polling_mode = _watcher_guard.is_none();
    let mut watch_lost = false;

    hooks.event(if polling_mode { "polling" } else { "armed" });
    // Second pass: anything written while the watch was arming produced no event.
    let (open, dir_present) = scan_and_emit(&project_path, &root, &mut state, &sink, &hooks).await;
    if !open {
        return;
    }
    hooks.event("scanned");

    let mut debounce_sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
    let mut missing_backoff_step: usize = 0;
    let mut poll_sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = if polling_mode {
        let delay = if dir_present {
            POLL_BACKOFF_STEPS[0]
        } else {
            POLL_BACKOFF_STEPS[missing_backoff_step]
        };
        Some(Box::pin(sleep(delay)))
    } else {
        None
    };

    loop {
        tokio::select! {
            biased;
            _ = sink.closed() => break,
            _ = async {
                match lose_watch.as_mut() {
                    Some(signal) => { let _ = signal.await; }
                    None => std::future::pending::<()>().await,
                }
            } => {
                // Models the Windows backend silently losing its native watch.
                lose_watch = None;
                watch_lost = true;
                drop(_watcher_guard.take());
                notify_rx.close();
                while notify_rx.try_recv().is_ok() {}
                debounce_sleep = None;
                // Fall back to interval reconciliation. Without this every arm of the
                // select is disabled once the native watch is gone -- the notify arm is
                // gated off by `!notify_rx.is_closed()`, the poll arm by `polling_mode`,
                // `lose_watch` is now None and `debounce_sleep` is None -- so the task
                // parks forever and DAG progress silently freezes until the app restarts.
                polling_mode = true;
                missing_backoff_step = 0;
                let (open, _) =
                    scan_and_emit(&project_path, &root, &mut state, &sink, &hooks).await;
                if !open {
                    break;
                }
                poll_sleep = Some(Box::pin(sleep(POLL_BACKOFF_STEPS[0])));
                hooks.event("lost-scanned");
            }
            _ = watch_lost_notify.notified(), if !watch_lost => {
                if watch_lost_flag.swap(false, Ordering::AcqRel) {
                    watch_lost = true;
                    drop(_watcher_guard.take());
                    debounce_sleep = None;
                    polling_mode = true;
                    missing_backoff_step = 0;
                    let (open, _) =
                        scan_and_emit(&project_path, &root, &mut state, &sink, &hooks).await;
                    if !open {
                        break;
                    }
                    poll_sleep = Some(Box::pin(sleep(POLL_BACKOFF_STEPS[0])));
                    hooks.event("lost-scanned");
                }
            }
            recv_res = notify_rx.recv(), if !notify_rx.is_closed() => {
                match recv_res {
                    Some(WatchSignal::Changed) => {
                        debounce_sleep = Some(Box::pin(sleep(Duration::from_millis(250))));
                    }
                    None => {
                        watch_lost = true;
                        drop(_watcher_guard.take());
                        debounce_sleep = None;
                        polling_mode = true;
                        missing_backoff_step = 0;
                        let (open, _) =
                            scan_and_emit(&project_path, &root, &mut state, &sink, &hooks).await;
                        if !open {
                            break;
                        }
                        poll_sleep = Some(Box::pin(sleep(POLL_BACKOFF_STEPS[0])));
                        hooks.event("lost-scanned");
                    }
                }
            }
            _ = async {
                match debounce_sleep.as_mut() {
                    Some(s) => s.as_mut().await,
                    None => std::future::pending().await,
                }
            }, if debounce_sleep.is_some() => {
                debounce_sleep = None;
                let (open, _) =
                    scan_and_emit(&project_path, &root, &mut state, &sink, &hooks).await;
                if !open {
                    break;
                }
                hooks.event("scanned");
            }
            _ = async {
                match poll_sleep.as_mut() {
                    Some(s) => s.as_mut().await,
                    None => std::future::pending().await,
                }
            }, if polling_mode && poll_sleep.is_some() => {
                let (open, dir_present) =
                    scan_and_emit(&project_path, &root, &mut state, &sink, &hooks).await;
                if !open {
                    break;
                }
                hooks.event("scanned");

                // Upgrade to a native watcher once the runs directory appears on disk.
                if dir_present && !watch_lost {
                    let root_for_upgrade = root.clone();
                    watch_target = ferryx_foundation::task::spawn_blocking(move || {
                        resolve_watch_target_sync(&root_for_upgrade)
                    })
                    .await
                    .unwrap_or_else(|_| watch_target.clone());
                    watch_lost_flag.store(false, Ordering::Release);
                    if let Some(watcher) = create_watcher(
                        &watch_target,
                        &notify_tx,
                        &watch_lost_flag,
                        &watch_lost_notify,
                    ) {
                        _watcher_guard = Some(watcher);
                        polling_mode = false;
                        poll_sleep = None;
                        missing_backoff_step = 0;
                        hooks.event("armed");
                        // Re-scan once after arming so events during setup are not missed.
                        let (open, _) =
                            scan_and_emit(&project_path, &root, &mut state, &sink, &hooks).await;
                        if !open {
                            break;
                        }
                        hooks.event("scanned");
                        continue;
                    }
                }

                let next_delay = if dir_present {
                    missing_backoff_step = 0;
                    POLL_BACKOFF_STEPS[0]
                } else {
                    missing_backoff_step =
                        (missing_backoff_step + 1).min(POLL_BACKOFF_STEPS.len() - 1);
                    POLL_BACKOFF_STEPS[missing_backoff_step]
                };
                poll_sleep = Some(Box::pin(sleep(next_delay)));
            }
        }
    }
}

pub fn spawn_dag_watcher(project_path: PathBuf, sink: TaggedSink) -> tokio::task::JoinHandle<()> {
    let tagged = project_path.to_string_lossy().to_string();
    ferryx_foundation::task::spawn(async move {
        run_watcher_loop(tagged, project_path, sink).await;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::DagRunStatus;
    use tokio::time::Instant;

    const FIXTURE_F107_JSON: &str =
        include_str!("testdata/dag_f107f318-ac78-46a2-b8c6-584b4e10eaa7.json");

    async fn next_event(
        events: &mut tokio::sync::mpsc::UnboundedReceiver<&'static str>,
        expected: &'static str,
    ) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if events.recv().await.expect("watcher event stream closed") == expected {
                    break;
                }
            }
        })
        .await
        .expect("watcher state deadline");
    }

    #[tokio::test]
    async fn test_dag_watcher_exits_when_idle_sink_closes() {
        let temp = tempfile::tempdir().expect("journal root");
        let root = temp.path().to_path_buf();
        std::fs::create_dir_all(root.join(".omo/senpi-task/dag/runs")).unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(10);
        let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let mut task = tokio::spawn(run_watcher_loop_observed(
            root.to_string_lossy().into_owned(),
            root,
            tx,
            WatcherHooks {
                events: Some(events_tx),
                scan: None,
            },
            None,
        ));
        next_event(&mut events, "scanned").await;
        drop(rx);
        let result = tokio::time::timeout(Duration::from_secs(3), &mut task).await;
        if result.is_err() {
            task.abort();
            let _ = task.await;
        }
        result
            .expect("idle watcher must release its native watch after sink closure")
            .expect("watcher task");
    }

    #[tokio::test]
    async fn test_dag_watcher_recovers_after_silent_watch_loss() {
        // Given an armed real native watch, with event subscriptions installed first.
        let temp = tempfile::tempdir().expect("owned journal root");
        let root = temp.path().to_path_buf();
        let dag = root.join(".omo/senpi-task/dag");
        let runs = dag.join("runs");
        std::fs::create_dir_all(&runs).expect("create watched directory");
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let (lose_tx, lose_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(run_watcher_loop_observed(
            root.to_string_lossy().into_owned(),
            root.clone(),
            tx,
            WatcherHooks {
                events: Some(events_tx),
                scan: None,
            },
            Some(lose_rx),
        ));
        let outcome = async {
            next_event(&mut events, "armed").await;
            next_event(&mut events, "scanned").await;
            // When the entire watched target is removed and the backend loses its handle.
            std::fs::remove_dir_all(&dag).expect("delete entire watch target");
            lose_tx.send(()).expect("inject silent backend loss");
            next_event(&mut events, "lost-scanned").await;
            std::fs::create_dir_all(&runs).expect("recreate journal");
            let checkpoint = runs.join("checkpoint.json");
            std::fs::write(
                &checkpoint,
                FIXTURE_F107_JSON.replace("\"status\":\"cancelled\"", "\"status\":\"running\""),
            )
            .expect("write recreated checkpoint");
            // Then periodic reconciliation must recover without any native notification.
            let first = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
            if let Ok(Some((_, snapshot))) = &first {
                assert_eq!(snapshot.status, DagRunStatus::Running);
            }
            if !matches!(first, Ok(Some(_))) {
                return (first, None);
            }
            std::fs::write(
                &checkpoint,
                FIXTURE_F107_JSON.replace("\"status\":\"cancelled\"", "\"status\":\"completed\""),
            )
            .expect("write subsequent update");
            let second = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
            (first, Some(second))
        }
        .await;
        task.abort();
        assert!(task.await.expect_err("watcher cancelled").is_cancelled());
        let first = outcome
            .0
            .expect("recreated journal must emit after silent watch loss")
            .expect("snapshot sink remains open");
        assert_eq!(first.0, root.to_string_lossy());
        let second = outcome
            .1
            .expect("subsequent update attempted")
            .expect("subsequent update deadline")
            .expect("subsequent snapshot");
        assert_eq!(second.1.status, DagRunStatus::Completed);
    }

    #[test]
    fn test_dag_scan_runs_off_async_worker() {
        // Given a current-thread runtime and externally controlled blocking scan boundary.
        let temp = tempfile::tempdir().expect("owned scan root");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        let async_thread = std::thread::current().id();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (sentinel_tx, sentinel_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = std::sync::Mutex::new(release_rx);
        let hooks = WatcherHooks {
            events: None,
            scan: Some(std::sync::Arc::new(move || {
                entered_tx
                    .send(std::thread::current().id())
                    .expect("record scan identity");
                release_rx
                    .lock()
                    .expect("release receiver")
                    .recv()
                    .expect("scan released");
            })),
        };
        let controller = std::thread::spawn(move || {
            let worker = entered_rx.recv_timeout(Duration::from_secs(5));
            // RED must release the scan too: a bounded deadline is not success evidence.
            let sentinel = sentinel_rx.recv_timeout(Duration::from_secs(2));
            release_tx.send(()).expect("release owned scan");
            (worker, sentinel)
        });
        // When the real scan starts, another task must run before its barrier is released.
        runtime.block_on(async {
            let (tx, _rx) = tokio::sync::mpsc::channel(10);
            let mut state = ScanState::default();
            let scan = scan_and_emit("owned", temp.path(), &mut state, &tx, &hooks);
            let sentinel = async {
                sentinel_tx.send(()).expect("async sentinel");
            };
            let ((open, _), ()) = tokio::join!(biased; scan, sentinel);
            assert!(open);
        });
        let (worker, sentinel) = controller.join().expect("controller joined");
        // Then neither metadata, file reads nor parsing may occupy the async worker.
        assert_ne!(
            worker.expect("scan entered"),
            async_thread,
            "scan must run off async worker"
        );
        sentinel.expect("async sentinel must execute before scan release");
    }

    #[tokio::test]
    async fn test_dag_watcher_detects_checkpoint_changes() {
        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let runs_dir = temp_dir.path().join(".omo/senpi-task/dag/runs");
        std::fs::create_dir_all(&runs_dir).expect("create runs dir");

        let file_path = runs_dir.join("dag_f107f318-ac78-46a2-b8c6-584b4e10eaa7.json");
        let initial_json =
            FIXTURE_F107_JSON.replace("\"status\":\"cancelled\"", "\"status\":\"running\"");
        std::fs::write(&file_path, &initial_json).expect("write initial json");

        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let _handle = spawn_dag_watcher(temp_dir.path().to_path_buf(), tx);

        let first = tokio::time::timeout(Duration::from_secs(20), rx.recv())
            .await
            .expect("first snapshot receive must not time out")
            .expect("first snapshot must be received");
        let (tagged_project, first) = first;
        assert_eq!(
            tagged_project,
            temp_dir.path().to_string_lossy().to_string()
        );
        assert_eq!(first.status, DagRunStatus::Running);

        let updated_json =
            FIXTURE_F107_JSON.replace("\"status\":\"cancelled\"", "\"status\":\"completed\"");
        std::fs::write(&file_path, &updated_json).expect("write updated json");

        let second = tokio::time::timeout(Duration::from_secs(20), rx.recv())
            .await
            .expect("second snapshot receive must not time out")
            .expect("second snapshot must be received");
        let (tagged_project_second, second) = second;
        assert_eq!(tagged_project_second, tagged_project);
        assert_eq!(second.status, DagRunStatus::Completed);
        assert_ne!((tagged_project, first), (tagged_project_second, second));
    }

    #[tokio::test]
    async fn test_dag_watcher_reports_journal_created_after_start() {
        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let _handle = spawn_dag_watcher(temp_dir.path().to_path_buf(), tx);

        let runs_dir = temp_dir.path().join(".omo/senpi-task/dag/runs");
        std::fs::create_dir_all(&runs_dir).expect("create runs dir");
        std::fs::write(
            runs_dir.join("dag_f107f318-ac78-46a2-b8c6-584b4e10eaa7.json"),
            FIXTURE_F107_JSON.replace("\"status\":\"cancelled\"", "\"status\":\"running\""),
        )
        .expect("write journal");

        let (tagged_project, snapshot) = tokio::time::timeout(Duration::from_secs(20), rx.recv())
            .await
            .expect("snapshot receive must not time out")
            .expect("snapshot must be received");
        assert_eq!(
            tagged_project,
            temp_dir.path().to_string_lossy().to_string()
        );
        assert_eq!(snapshot.status, DagRunStatus::Running);
    }

    #[tokio::test]
    async fn test_dag_watcher_reports_changes_under_a_noise_named_ancestor() {
        // A project inside `~/.cache` (or `dist`, `target`, ...) is still watched natively.
        let temp = tempfile::tempdir().expect("owned root");
        let root = temp.path().join(".cache").join("project");
        let runs = root.join(".omo/senpi-task/dag/runs");
        std::fs::create_dir_all(&runs).expect("create runs dir");
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(run_watcher_loop_observed(
            root.to_string_lossy().into_owned(),
            root,
            tx,
            WatcherHooks {
                events: Some(events_tx),
                scan: None,
            },
            None,
        ));
        // Armed means no polling fallback: only a delivered native event can produce the run.
        next_event(&mut events, "armed").await;
        next_event(&mut events, "scanned").await;
        std::fs::write(
            runs.join("dag_f107f318-ac78-46a2-b8c6-584b4e10eaa7.json"),
            FIXTURE_F107_JSON.replace("\"status\":\"cancelled\"", "\"status\":\"running\""),
        )
        .expect("write journal");
        let received = tokio::time::timeout(Duration::from_secs(20), rx.recv()).await;
        task.abort();
        let (_, snapshot) = received
            .expect("a journal write below a noise-named ancestor must reach the sink")
            .expect("snapshot sink open");
        assert_eq!(snapshot.status, DagRunStatus::Running);
    }

    #[tokio::test]
    #[ignore]
    async fn dag_live_tail() {
        let dir = std::env::var("FERRYX_DAG_TAIL_DIR").unwrap_or_else(|_| ".".to_string());
        let path = PathBuf::from(dir);
        let (tx, mut rx) = tokio::sync::mpsc::channel(100);
        let _handle = spawn_dag_watcher(path, tx);
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(snapshot)) => {
                    println!(
                        "runId: {}, status: {:?}, counts: total={}, completed={}, failed={}, cancelled={}, running={}, skipped={}",
                        snapshot.1.run_id,
                        snapshot.1.status,
                        snapshot.1.counts.total,
                        snapshot.1.counts.completed,
                        snapshot.1.counts.failed,
                        snapshot.1.counts.cancelled,
                        snapshot.1.counts.running,
                        snapshot.1.counts.skipped,
                    );
                }
                _ => break,
            }
        }
    }
}
