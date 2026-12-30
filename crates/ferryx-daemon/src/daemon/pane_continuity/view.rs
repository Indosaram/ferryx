//! Each workspace's view document: the worktree order and the unread and needs-input marks of its
//! panes, kept by the daemon that owns those panes.
//!
//! Marks follow the agent observations and read episodes of the gateway's event bus. A mark is
//! keyed by layout leaf, so it survives a replaced session id, and goes away with its pane: when
//! no saved layout holds the leaf, or the pane's record says it was closed.

use super::records::PaneRecorder;
use super::store::{
    wait_for_other_revision, PaneContinuityStore, PaneState, PaneStoreError, WorkspaceViews,
};
use crate::agent_control::events::AgentEventBus;
use crate::agent_control::AgentControlState;
use crate::remote::machine_protocol::{
    validate_workspace_view_put, PaneMark, PaneMarkRead, PaneMarkState, SharedPane, WorkspaceView,
};
use ferryx_remote_gateway::machine_backend::{validate_layout_workspace_id, ViewPutError};
use parking_lot::RwLock;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{broadcast, watch};

/// Most workspaces a daemon keeps a view document for.
pub const MAX_WORKSPACE_VIEWS: usize = 256;

/// How long after a refused or failed write the marks are read and written again.
const MARKS_RETRY: Duration = Duration::from_secs(1);

/// Trailing coalescing window for bursts of agent observations, layout ticks, and pane record
/// updates inside `WorkspaceViewService::follow()`, collapsing burst double-`fsync` storms into
/// a single atomic `write_private_json` commit.
const MARKS_DEBOUNCE: Duration = Duration::from_millis(150);

/// What the agent in one session is doing, as far as marks care.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PaneReading {
    state: AgentControlState,
    episode_id: Option<String>,
    state_since_ms: Option<i64>,
    read: bool,
}

impl PaneReading {
    /// What the bus says about the session now. A queued observation only says that something
    /// changed: applying its own content could put an older state over a newer one, or pair it
    /// with a later episode.
    fn current(bus: &AgentEventBus, session_id: &str) -> Option<Self> {
        loop {
            let latest = bus.latest(session_id)?;
            let episode_id = bus.episode_id(session_id);
            // The episode is read apart from the observation, so both must be of one publish.
            if bus.latest(session_id).as_ref() == Some(&latest) {
                return Some(Self {
                    state: latest.state,
                    episode_id,
                    state_since_ms: latest.state_since_ms,
                    read: latest.read,
                });
            }
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

fn stored_view(views: &WorkspaceViews, workspace_id: &str) -> WorkspaceView {
    views
        .views
        .get(workspace_id)
        .cloned()
        .unwrap_or_else(|| WorkspaceView::empty(workspace_id))
}

/// Stores the next revision of a document, making room by dropping one without marks.
fn store_next_revision(views: &mut WorkspaceViews, mut next: WorkspaceView) -> WorkspaceView {
    next.revision = next.revision.saturating_add(1);
    if !views.views.contains_key(&next.workspace_id) && views.views.len() >= MAX_WORKSPACE_VIEWS {
        let victim = views
            .views
            .values()
            .find(|view| view.marks.is_empty())
            .or_else(|| views.views.values().next())
            .map(|view| view.workspace_id.clone());
        if let Some(victim) = victim {
            views.views.remove(&victim);
        }
    }
    views.views.insert(next.workspace_id.clone(), next.clone());
    next
}

fn collect_leaves(pane: &SharedPane, leaves: &mut BTreeMap<String, String>) {
    match pane {
        SharedPane::Leaf {
            leaf_id,
            backend_session_id,
            ..
        } => {
            // A workspace-level and a worktree document may both hold a leaf; keep the one that
            // names a session.
            let session = leaves.entry(leaf_id.clone()).or_default();
            if session.is_empty() {
                session.clone_from(backend_session_id);
            }
        }
        SharedPane::Split { first, second, .. } => {
            collect_leaves(first, leaves);
            collect_leaves(second, leaves);
        }
    }
}

fn apply_reading(marks: &mut Vec<PaneMark>, leaf_id: &str, reading: &PaneReading, now: u64) {
    let held = marks.iter().position(|mark| mark.leaf_id == leaf_id);
    let waiting = held.filter(|index| marks[*index].state == PaneMarkState::NeedsInput);
    let (state, episode_id) = match reading.state {
        AgentControlState::Working => {
            // Whatever the agent asked has been answered.
            if let Some(index) = waiting {
                marks.remove(index);
            }
            // The next turn can begin before the finished one was applied; it is still unread.
            let Some(episode) = reading
                .episode_id
                .clone()
                .filter(|episode| episode.starts_with("done:") && !reading.read)
            else {
                return;
            };
            (PaneMarkState::Unread, episode)
        }
        AgentControlState::Blocked => {
            let prompt = reading
                .episode_id
                .clone()
                .filter(|episode| episode.starts_with("prompt:"));
            let episode = prompt.unwrap_or_else(|| {
                format!("blocked:{}", reading.state_since_ms.unwrap_or_default())
            });
            (PaneMarkState::NeedsInput, episode)
        }
        AgentControlState::Idle | AgentControlState::Unknown => {
            let Some(episode) = reading.episode_id.clone() else {
                return;
            };
            if episode.starts_with("done:") {
                (PaneMarkState::Unread, episode)
            } else {
                // The same prompt is no longer open. A restored session never saw it, so a
                // mark that survived a restart stays.
                if reading.state == AgentControlState::Idle {
                    if let Some(index) = waiting.filter(|index| marks[*index].episode_id == episode)
                    {
                        marks.remove(index);
                    }
                }
                return;
            }
        }
    };
    let read = reading.read && reading.episode_id.as_ref() == Some(&episode_id);
    // Looked up again: the answered prompt's mark may be gone.
    let held = marks.iter().position(|mark| mark.leaf_id == leaf_id);
    match held {
        Some(index) if marks[index].episode_id == episode_id => {
            let mark = &mut marks[index];
            mark.state = state;
            if read && mark.read_at.is_none() {
                mark.read_at = Some(now);
            }
        }
        _ => {
            let mark = PaneMark {
                leaf_id: leaf_id.to_owned(),
                state,
                episode_id,
                read_at: read.then_some(now),
            };
            match held {
                Some(index) => marks[index] = mark,
                None if !read => marks.push(mark),
                None => {}
            }
        }
    }
}

/// Brings every document's marks in line with the saved layouts and the readings of their panes.
fn refresh_marks(
    views: &mut WorkspaceViews,
    store: &PaneContinuityStore,
    recorder: &PaneRecorder,
    reading_of: &dyn Fn(&str) -> Option<PaneReading>,
) {
    let mut panes: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for layout in &store.layouts().layouts {
        let leaves = panes.entry(layout.workspace_id.clone()).or_default();
        for tree in layout.tabs.iter().filter_map(|tab| tab.pane_tree.as_ref()) {
            collect_leaves(tree, leaves);
        }
    }
    for leaves in panes.values_mut() {
        leaves.retain(|_, session| {
            session.is_empty()
                || !recorder
                    .get(session)
                    .is_some_and(|record| record.state == PaneState::Closed)
        });
    }
    let workspaces: BTreeSet<String> = views.views.keys().chain(panes.keys()).cloned().collect();
    let now = now_ms();
    for workspace_id in workspaces {
        let current = stored_view(views, &workspace_id);
        let mut next = current.clone();
        let leaves = panes.get(&workspace_id);
        next.marks
            .retain(|mark| leaves.is_some_and(|leaves| leaves.contains_key(&mark.leaf_id)));
        for (leaf_id, session_id) in leaves.into_iter().flatten() {
            // A paired session's marks belong to the daemon that owns it.
            if crate::terminal::paired_runtime::Runtime::owns(session_id) {
                continue;
            }
            if let Some(reading) = reading_of(session_id) {
                apply_reading(&mut next.marks, leaf_id, &reading, now);
            }
        }
        if next != current {
            store_next_revision(views, next);
        }
    }
}

pub struct WorkspaceViewService {
    store: Arc<PaneContinuityStore>,
    /// Ticked by every saved write; view long-polls park on it.
    generation: watch::Sender<u64>,
    change_listener: RwLock<Option<ChangeListener>>,
}

/** Told each workspace whose view revision a saved write moved. */
pub type ChangeListener = Arc<dyn Fn(&str) + Send + Sync>;

impl WorkspaceViewService {
    pub fn new(store: Arc<PaneContinuityStore>) -> Self {
        Self {
            store,
            generation: watch::channel(0).0,
            change_listener: RwLock::new(None),
        }
    }

    pub fn set_change_listener(&self, listener: ChangeListener) {
        *self.change_listener.write() = Some(listener);
    }

    pub async fn view(&self, workspace_id: &str) -> WorkspaceView {
        stored_view(&self.store.views(), workspace_id)
    }

    /// Parks while the stored revision is `after_revision`, at most `timeout`.
    pub async fn wait_view(
        &self,
        workspace_id: &str,
        after_revision: u64,
        timeout: Duration,
    ) -> WorkspaceView {
        wait_for_other_revision(
            self.generation.subscribe(),
            after_revision,
            timeout,
            || stored_view(&self.store.views(), workspace_id),
            |view| view.revision,
        )
        .await
    }

    /// Compare-and-set of the order and of reads. A read applies only to the episode it names,
    /// so an old read never clears a newer mark. The new revision is on disk before it is
    /// returned or served.
    pub async fn put(
        &self,
        workspace_id: &str,
        base_revision: u64,
        worktree_order: Option<Vec<String>>,
        read: Vec<PaneMarkRead>,
    ) -> Result<WorkspaceView, ViewPutError> {
        if !validate_layout_workspace_id(workspace_id)
            || !validate_workspace_view_put(worktree_order.as_deref(), &read)
        {
            return Err(ViewPutError::Invalid);
        }
        let workspace = workspace_id.to_owned();
        let written = self
            .commit(move |views| {
                let current = stored_view(views, &workspace);
                if current.revision != base_revision {
                    return Err(current);
                }
                let mut next = current.clone();
                if let Some(order) = worktree_order {
                    next.worktree_order = order;
                }
                let now = now_ms();
                for mark in &mut next.marks {
                    let seen = read.iter().any(|read| {
                        read.leaf_id == mark.leaf_id && read.episode_id == mark.episode_id
                    });
                    if seen && mark.read_at.is_none() {
                        mark.read_at = Some(now);
                    }
                }
                Ok(if next == current {
                    current
                } else {
                    store_next_revision(views, next)
                })
            })
            .await;
        match written {
            Ok(Ok(view)) => Ok(view),
            Ok(Err(current)) => Err(ViewPutError::Conflict(current)),
            Err(error) => {
                tracing::warn!(%error, workspace_id, "Could not save a workspace view");
                Err(ViewPutError::Unavailable)
            }
        }
    }

    /// One compare-and-set on the blocking pool. Waiters are woken from the writing task, so a
    /// caller that goes away cannot leave a saved revision unannounced.
    async fn commit<R: Send + 'static, E: Send + 'static>(
        &self,
        change: impl FnOnce(&mut WorkspaceViews) -> Result<R, E> + Send + 'static,
    ) -> Result<Result<R, E>, PaneStoreError> {
        let store = Arc::clone(&self.store);
        let generation = self.generation.clone();
        let listener = self.change_listener.read().clone();
        ferryx_foundation::task::spawn_blocking(move || {
            let mut changed = Vec::new();
            let written = store.update_views_blocking(|views| {
                let before: HashMap<String, u64> = views
                    .views
                    .iter()
                    .map(|(id, view)| (id.clone(), view.revision))
                    .collect();
                let result = change(views);
                changed = views
                    .views
                    .iter()
                    .filter(|(id, view)| before.get(*id) != Some(&view.revision))
                    .map(|(id, _)| id.clone())
                    .collect();
                result
            });
            if matches!(written, Ok(Ok(_))) {
                generation.send_modify(|value| *value = value.wrapping_add(1));
                if let Some(listener) = listener {
                    changed.iter().for_each(|id| listener(id));
                }
            }
            written
        })
        .await?
    }

    /// Returns whether the marks are saved.
    async fn refresh(
        &self,
        recorder: &Arc<PaneRecorder>,
        reading_of: impl Fn(&str) -> Option<PaneReading> + Send + 'static,
    ) -> bool {
        let store = Arc::clone(&self.store);
        let recorder = Arc::clone(recorder);
        let written = self
            .commit(move |views| {
                refresh_marks(views, &store, &recorder, &reading_of);
                Ok::<_, std::convert::Infallible>(())
            })
            .await;
        match written {
            Ok(_) => true,
            // A successor owns the files now and follows its own observations, unless the handover
            // is aborted.
            Err(PaneStoreError::HandedOver) => false,
            Err(error) => {
                tracing::warn!(%error, "Could not save pane marks");
                false
            }
        }
    }

    /// Follows agent observations, saved layouts and pane records until the layouts' sender is
    /// gone. Subscribes before returning, so no observation published afterwards is missed.
    pub(crate) fn follow(
        self: Arc<Self>,
        bus: Arc<AgentEventBus>,
        recorder: Arc<PaneRecorder>,
        layouts: watch::Receiver<u64>,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        self.follow_with_debounce(bus, recorder, layouts, MARKS_DEBOUNCE)
    }

    fn follow_with_debounce(
        self: Arc<Self>,
        bus: Arc<AgentEventBus>,
        recorder: Arc<PaneRecorder>,
        mut layouts: watch::Receiver<u64>,
        debounce: Duration,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut observations = bus.subscribe();
        let mut records = recorder.subscribe();
        async move {
            // Repaints arrive constantly; only a changed reading is worth a write.
            let mut seen: HashMap<String, PaneReading> = HashMap::new();
            // When marks that were not saved are due again.
            let mut retry_at: Option<tokio::time::Instant> = None;
            // Pending changes accumulated during the coalescing window.
            let mut pending_sessions: HashMap<String, PaneReading> = HashMap::new();
            let mut pending_full_refresh = false;
            let mut flush_at: Option<tokio::time::Instant> = None;

            loop {
                let retry = async {
                    match retry_at {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                    self.store.writes_open().await;
                };
                let flush = async {
                    match flush_at {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                };

                let mut closed = false;
                let mut do_flush = false;

                // Ticks first: they read every pane's current state, which covers what is queued.
                tokio::select! {
                    biased;
                    changed = layouts.changed() => match changed {
                        Ok(()) => {
                            pending_full_refresh = true;
                            flush_at.get_or_insert_with(|| tokio::time::Instant::now() + debounce);
                        }
                        Err(_) => closed = true,
                    },
                    changed = records.changed() => match changed {
                        Ok(()) => {
                            pending_full_refresh = true;
                            flush_at.get_or_insert_with(|| tokio::time::Instant::now() + debounce);
                        }
                        Err(_) => closed = true,
                    },
                    () = retry => {
                        pending_full_refresh = true;
                        do_flush = true;
                    }
                    () = flush => {
                        do_flush = true;
                    }
                    observation = observations.recv() => match observation {
                        Ok(observation) => {
                            if !pending_full_refresh {
                                let session_id = observation.session_id;
                                if let Some(reading) = PaneReading::current(&bus, &session_id) {
                                    if seen.get(&session_id) != Some(&reading) {
                                        seen.insert(session_id.clone(), reading.clone());
                                        pending_sessions.insert(session_id, reading);
                                        flush_at.get_or_insert_with(|| {
                                            tokio::time::Instant::now() + debounce
                                        });
                                    }
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            pending_full_refresh = true;
                            flush_at.get_or_insert_with(|| tokio::time::Instant::now() + debounce);
                        }
                        Err(broadcast::error::RecvError::Closed) => closed = true,
                    },
                }

                // Drain any additional queued ticks/observations before deciding whether to commit.
                if !closed {
                    if layouts.has_changed().unwrap_or(false) {
                        let _ = layouts.borrow_and_update();
                        pending_full_refresh = true;
                        flush_at.get_or_insert_with(|| tokio::time::Instant::now() + debounce);
                    }
                    if records.has_changed().unwrap_or(false) {
                        let _ = records.borrow_and_update();
                        pending_full_refresh = true;
                        flush_at.get_or_insert_with(|| tokio::time::Instant::now() + debounce);
                    }
                    loop {
                        match observations.try_recv() {
                            Ok(observation) => {
                                if !pending_full_refresh {
                                    let session_id = observation.session_id;
                                    if let Some(reading) = PaneReading::current(&bus, &session_id) {
                                        if seen.get(&session_id) != Some(&reading) {
                                            seen.insert(session_id.clone(), reading.clone());
                                            pending_sessions.insert(session_id, reading);
                                            flush_at.get_or_insert_with(|| {
                                                tokio::time::Instant::now() + debounce
                                            });
                                        }
                                    }
                                }
                            }
                            Err(broadcast::error::TryRecvError::Empty) => break,
                            Err(broadcast::error::TryRecvError::Lagged(_)) => {
                                pending_full_refresh = true;
                                flush_at
                                    .get_or_insert_with(|| tokio::time::Instant::now() + debounce);
                            }
                            Err(broadcast::error::TryRecvError::Closed) => {
                                closed = true;
                                break;
                            }
                        }
                    }
                }

                let has_pending = pending_full_refresh || !pending_sessions.is_empty();
                if (do_flush || closed) && has_pending {
                    flush_at = None;
                    if pending_full_refresh {
                        pending_full_refresh = false;
                        pending_sessions.clear();
                        seen.clear();
                        let bus = Arc::clone(&bus);
                        let saved = self
                            .refresh(&recorder, move |id| PaneReading::current(&bus, id))
                            .await;
                        retry_at = (!saved).then(|| tokio::time::Instant::now() + MARKS_RETRY);
                    } else {
                        let batch = std::mem::take(&mut pending_sessions);
                        let saved = self
                            .refresh(&recorder, move |id| batch.get(id).cloned())
                            .await;
                        if !saved {
                            retry_at
                                .get_or_insert_with(|| tokio::time::Instant::now() + MARKS_RETRY);
                        }
                    }
                } else if do_flush {
                    flush_at = None;
                }

                if closed {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::events::ObservationDraft;
    use ferryx_agent_control_proto::{AgentStateSource, AgentTier};

    fn make_draft(session_id: &str, state: AgentControlState) -> ObservationDraft {
        ObservationDraft {
            session_id: session_id.to_string(),
            state,
            state_source: AgentStateSource::Provider,
            tier: AgentTier::Native,
            prompt_id: None,
            kind: None,
            screen_revision: None,
            workspace_id: None,
            outcome: None,
            interrupted: false,
            lease_expires_at_ms: None,
        }
    }

    #[tokio::test]
    async fn follow_coalesces_burst_of_agent_transitions_into_single_commit() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(PaneContinuityStore::load(dir.path()));
        let service = Arc::new(WorkspaceViewService::new(Arc::clone(&store)));
        let recorder = Arc::new(PaneRecorder::new(
            Arc::clone(&store),
            crate::daemon::role_panes::RolePanes::beside(&dir.path().join("pane-continuity.json")),
        ));
        let bus = Arc::new(AgentEventBus::new(128));
        let (layouts_tx, layouts_rx) = watch::channel(0_u64);

        let follow_task = tokio::spawn(Arc::clone(&service).follow_with_debounce(
            Arc::clone(&bus),
            Arc::clone(&recorder),
            layouts_rx,
            Duration::from_millis(80),
        ));

        // Burst of 30 transitions across 10 sessions + 5 layout ticks within a few milliseconds.
        for i in 0..30usize {
            let state = if i % 2 == 0 {
                AgentControlState::Working
            } else {
                AgentControlState::Idle
            };
            bus.publish(make_draft(&format!("sess-{}", i % 10), state));
            if i % 6 == 0 {
                layouts_tx.send_modify(|v| *v += 1);
            }
        }

        // Wait for the single coalesced commit.
        let mut gen_rx = service.generation.subscribe();
        tokio::time::timeout(Duration::from_secs(2), gen_rx.changed())
            .await
            .expect("coalesced commit must fire within bound")
            .unwrap();
        let commits = *gen_rx.borrow();
        assert!(
            commits <= 2,
            "30 burst transitions + 5 layout ticks must coalesce into 1-2 commits (got {commits})"
        );

        drop(layouts_tx);
        tokio::time::timeout(Duration::from_secs(2), follow_task)
            .await
            .expect("follow task exits cleanly on shutdown")
            .unwrap();
    }

    #[tokio::test]
    async fn follow_flushes_pending_changes_on_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(PaneContinuityStore::load(dir.path()));
        let service = Arc::new(WorkspaceViewService::new(Arc::clone(&store)));
        let recorder = Arc::new(PaneRecorder::new(
            Arc::clone(&store),
            crate::daemon::role_panes::RolePanes::beside(&dir.path().join("pane-continuity.json")),
        ));
        let bus = Arc::new(AgentEventBus::new(32));
        let (layouts_tx, layouts_rx) = watch::channel(0_u64);

        // Long debounce (10s) to verify shutdown flushes pending work immediately without waiting.
        let follow_task = tokio::spawn(Arc::clone(&service).follow_with_debounce(
            Arc::clone(&bus),
            Arc::clone(&recorder),
            layouts_rx,
            Duration::from_secs(10),
        ));

        bus.publish(make_draft("sess-shutdown", AgentControlState::Blocked));
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(layouts_tx);

        tokio::time::timeout(Duration::from_secs(2), follow_task)
            .await
            .expect("follow must flush and exit immediately on channel close")
            .unwrap();
        assert!(
            *service.generation.borrow() >= 1,
            "pending transitions must be flushed before follow exits"
        );
    }

    #[tokio::test]
    #[ignore = "10WH benchmark"]
    async fn bench_10wh_workspace_view_follow_burst() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(PaneContinuityStore::load(dir.path()));
        let service = Arc::new(WorkspaceViewService::new(Arc::clone(&store)));
        let recorder = Arc::new(PaneRecorder::new(
            Arc::clone(&store),
            crate::daemon::role_panes::RolePanes::beside(&dir.path().join("pane-continuity.json")),
        ));
        let bus = Arc::new(AgentEventBus::new(256));
        let (layouts_tx, layouts_rx) = watch::channel(0_u64);

        let follow_task = tokio::spawn(Arc::clone(&service).follow(
            Arc::clone(&bus),
            Arc::clone(&recorder),
            layouts_rx,
        ));

        let mut gen_rx = service.generation.subscribe();
        let t0 = std::time::Instant::now();
        for i in 0..30usize {
            let state = if i % 2 == 0 {
                AgentControlState::Working
            } else {
                AgentControlState::Idle
            };
            bus.publish(make_draft(&format!("bench-sess-{}", i % 10), state));
        }
        tokio::time::timeout(Duration::from_secs(5), gen_rx.changed())
            .await
            .unwrap()
            .unwrap();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let commits = *gen_rx.borrow();
        println!(
            "10WH_BENCH workspace_view_follow_burst events=30 commits={} elapsed_ms={:.2}",
            commits, elapsed_ms
        );

        drop(layouts_tx);
        let _ = follow_task.await;
    }
}
