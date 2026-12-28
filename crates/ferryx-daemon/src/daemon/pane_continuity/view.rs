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
use futures_util::future::BoxFuture;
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

/// Whether a supervisor hub holds the worktree order of a workspace.
pub type LaneOrderHolder = Arc<dyn Fn(String) -> BoxFuture<'static, bool> + Send + Sync>;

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

/// Whether the hub's lifecycle `model` orders any row of `workspace_id`. Sections and row keys
/// may name the workspace alone or as `<machine>~<workspace>`.
pub fn model_holds_order(model: &serde_json::Value, workspace_id: &str) -> bool {
    let names = |segment: &str| {
        segment == workspace_id
            || segment
                .rsplit_once('~')
                .is_some_and(|(_, id)| id == workspace_id)
    };
    model["sections"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|section| {
            let Some(rows) = section["rows"].as_array().filter(|rows| !rows.is_empty()) else {
                return false;
            };
            section["workspaceId"].as_str().is_some_and(names)
                || rows.iter().any(|row| {
                    row["worktreeKey"]
                        .as_str()
                        .and_then(|key| key.get(2..))
                        .and_then(|rest| rest.split_once('/'))
                        .is_some_and(|(segment, _)| names(segment))
                })
        })
}

/// The supervisor hub's answer, forwarded to the lease holder on a standby. A holder that cannot
/// be asked still owns the order. A parked or never-opened hub holds none and stays closed.
#[cfg(feature = "hub")]
pub(crate) fn hub_lane_order_holder() -> LaneOrderHolder {
    const HUB_ANSWER_TIMEOUT: Duration = Duration::from_secs(3);
    Arc::new(|workspace_id| {
        Box::pin(async move {
            let read = crate::hub_runtime::lane_model_without_opening();
            match tokio::time::timeout(HUB_ANSWER_TIMEOUT, read).await {
                Ok(Ok(Some((200, model)))) => model_holds_order(&model, &workspace_id),
                Ok(Ok(_)) => false,
                Ok(Err(failure)) => failure.code == "SUPERVISOR_STANDBY",
                Err(_) => true,
            }
        })
    })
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
    lane_order_holder: RwLock<Option<LaneOrderHolder>>,
    change_listener: RwLock<Option<ChangeListener>>,
}

/** Told each workspace whose view revision a saved write moved. */
pub type ChangeListener = Arc<dyn Fn(&str) + Send + Sync>;

impl WorkspaceViewService {
    pub fn new(store: Arc<PaneContinuityStore>) -> Self {
        Self {
            store,
            generation: watch::channel(0).0,
            lane_order_holder: RwLock::new(None),
            change_listener: RwLock::new(None),
        }
    }

    pub fn set_change_listener(&self, listener: ChangeListener) {
        *self.change_listener.write() = Some(listener);
    }

    pub fn set_lane_order_holder(&self, holder: LaneOrderHolder) {
        *self.lane_order_holder.write() = Some(holder);
    }

    async fn hub_holds_order(&self, workspace_id: &str) -> bool {
        let holder = self.lane_order_holder.read().clone();
        match holder {
            Some(holder) => holder(workspace_id.to_owned()).await,
            None => false,
        }
    }

    /// The document as clients see it: without an order while a hub owns it.
    async fn served(&self, mut view: WorkspaceView) -> WorkspaceView {
        if self.hub_holds_order(&view.workspace_id).await {
            view.worktree_order = None;
        }
        view
    }

    pub async fn view(&self, workspace_id: &str) -> WorkspaceView {
        let view = stored_view(&self.store.views(), workspace_id);
        self.served(view).await
    }

    /// Parks while the stored revision is `after_revision`, at most `timeout`.
    pub async fn wait_view(
        &self,
        workspace_id: &str,
        after_revision: u64,
        timeout: Duration,
    ) -> WorkspaceView {
        let view = wait_for_other_revision(
            self.generation.subscribe(),
            after_revision,
            timeout,
            || stored_view(&self.store.views(), workspace_id),
            |view| view.revision,
        )
        .await;
        self.served(view).await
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
        let hub_owned = self.hub_holds_order(workspace_id).await;
        let serve = |mut view: WorkspaceView| {
            if hub_owned {
                view.worktree_order = None;
            }
            view
        };
        if hub_owned && worktree_order.is_some() {
            let current = stored_view(&self.store.views(), workspace_id);
            return Err(ViewPutError::HubOwnsOrder(serve(current)));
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
                    next.worktree_order = Some(order);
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
            Ok(Ok(view)) => Ok(serve(view)),
            Ok(Err(current)) => Err(ViewPutError::Conflict(serve(current))),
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
        mut layouts: watch::Receiver<u64>,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut observations = bus.subscribe();
        let mut records = recorder.subscribe();
        async move {
            // Repaints arrive constantly; only a changed reading is worth a write.
            let mut seen: HashMap<String, PaneReading> = HashMap::new();
            // When marks that were not saved are due again.
            let mut retry_at: Option<tokio::time::Instant> = None;
            loop {
                let retry = async {
                    match retry_at {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                    self.store.writes_open().await;
                };
                // Ticks first: they read every pane's current state, which covers what is queued.
                let observation = tokio::select! {
                    biased;
                    changed = layouts.changed() => match changed {
                        Ok(()) => None,
                        Err(_) => break,
                    },
                    changed = records.changed() => match changed {
                        Ok(()) => None,
                        Err(_) => break,
                    },
                    () = retry => None,
                    observation = observations.recv() => match observation {
                        Ok(observation) => Some(observation),
                        Err(broadcast::error::RecvError::Lagged(_)) => None,
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                };
                match observation {
                    Some(observation) => {
                        let session_id = observation.session_id;
                        let Some(reading) = PaneReading::current(&bus, &session_id) else {
                            continue;
                        };
                        if seen.get(&session_id) == Some(&reading) {
                            continue;
                        }
                        seen.insert(session_id.clone(), reading.clone());
                        let saved = self
                            .refresh(&recorder, move |id| {
                                (id == session_id).then(|| reading.clone())
                            })
                            .await;
                        if !saved {
                            retry_at
                                .get_or_insert_with(|| tokio::time::Instant::now() + MARKS_RETRY);
                        }
                    }
                    None => {
                        seen.clear();
                        let bus = Arc::clone(&bus);
                        let saved = self
                            .refresh(&recorder, move |id| PaneReading::current(&bus, id))
                            .await;
                        retry_at = (!saved).then(|| tokio::time::Instant::now() + MARKS_RETRY);
                    }
                }
            }
        }
    }
}
