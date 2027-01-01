//! Gives a pane that waits for a tab one in the shared layout of its worktree, whether or not any
//! window shows that worktree. A desktop does the same for the worktree on its screen; the tab id
//! is derived from the session, so both write the same tab.

use super::document_key::is_checkout;
use super::records::{current_id_in, is_background, named_sessions, TAB_GRACE_MS};
use super::recovery::{remove_leaves, remove_leaves_where};
use super::store::{rest_of, LayoutChange, PaneLayouts, PaneRecord, PaneState, PaneTab};
use crate::daemon::session_service::{
    bump_layout_generation, eviction_for, is_layout_of, new_layout_start, store_bucket,
    touch_layout, validate_layout_tabs, DaemonSessionService, LayoutKey, MAX_SHARED_LAYOUT_TABS,
};
use crate::daemon::ssh_layouts::target_path;
use crate::remote::machine_protocol::{SharedLayout, SharedPane, SharedProviderSession, SharedTab};
use crate::remote::workspace_catalog::Catalog;
use crate::ssh::runtime::RemotePlatform;
use ferryx_foundation::worktree_naming::{is_worktree_dir, worktree_layout_key};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::time::Instant;

/// How long after a failed placement the next one starts; doubles up to the longest.
const FIRST_PLACEMENT_RETRY: Duration = Duration::from_secs(5);
const MAX_PLACEMENT_RETRY: Duration = Duration::from_secs(5 * 60);

pub(super) fn resolved(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `None` for a project that is not, or no longer, one of this machine.
pub(in crate::daemon) fn project_root(catalog: &Catalog, workspace_id: &str) -> Option<PathBuf> {
    let registered = catalog.workspaces.get(workspace_id);
    let desktop_only = || {
        let mut members = catalog.desktop_local_projects.iter().flatten();
        members.find(|member| member.workspace_id == workspace_id)
    };
    registered
        .map(|row| row.repo_root.clone())
        .or_else(|| desktop_only().map(|member| member.repo_root.clone()))
}

/// The document of the deepest worktree that holds `cwd`, named as the clients name it. The shell of
/// a pane may have gone anywhere: outside the project it belongs to the main checkout.
fn worktree_key(
    workspace_id: &str,
    root: &Path,
    listed: &[(PathBuf, PathBuf)],
    cwd: &Path,
) -> String {
    let here = resolved(&root.join(cwd));
    let deepest = listed
        .iter()
        .filter(|(path, _)| here.starts_with(path))
        .max_by_key(|(path, _)| path.components().count());
    match deepest {
        Some((path, named)) if *path != resolved(root) => {
            worktree_layout_key(&named.to_string_lossy(), workspace_id)
        }
        _ => "main".to_owned(),
    }
}

/// Starts the id of every leaf that the daemon placed.
const OWNER_LEAF: &str = "pane:owner-";
/// The same for the id of a tab.
const OWNER_TAB: &str = "tab:owner-";

fn owner_tab(record: &PaneRecord) -> SharedTab {
    let mut leaf = SharedPane::leaf(
        format!("{OWNER_LEAF}{}", record.session_id),
        record.session_id.clone(),
    );
    if let SharedPane::Leaf {
        agent_type,
        provider_session,
        ..
    } = &mut leaf
    {
        agent_type.clone_from(&record.agent_type);
        *provider_session = record
            .provider_session
            .as_ref()
            .map(|session| SharedProviderSession {
                key: session.key,
                id: session.id.clone(),
            });
    }
    SharedTab {
        id: format!("{OWNER_TAB}{}", record.session_id),
        kind: "terminal".into(),
        label: "Terminal".into(),
        pinned: false,
        custom_label: None,
        unpinned: false,
        pane_tree: Some(leaf),
        content: None,
    }
}

/// The current ids of the panes in some tabs.
#[derive(Default)]
struct PanesOf {
    window: HashSet<String>,
    /// Those that no leaf of a window shows there.
    daemon: HashSet<String>,
}

impl PanesOf {
    fn new(tabs: &[SharedTab], records: &BTreeMap<String, PaneRecord>) -> Self {
        let mut panes = Self::default();
        let mut left: Vec<_> = tabs
            .iter()
            .filter_map(|tab| tab.pane_tree.as_ref())
            .collect();
        while let Some(pane) = left.pop() {
            match pane {
                SharedPane::Split { first, second, .. } => left.extend([&**first, &**second]),
                SharedPane::Leaf {
                    leaf_id,
                    backend_session_id,
                    ..
                } => {
                    let by_daemon = leaf_id.starts_with(OWNER_LEAF);
                    let placed = if by_daemon {
                        &mut panes.daemon
                    } else {
                        &mut panes.window
                    };
                    if !backend_session_id.is_empty() {
                        placed.insert(current_id_in(records, backend_session_id));
                    }
                }
            }
        }
        panes.daemon.retain(|id| !panes.window.contains(id));
        panes
    }
}

/// Takes out of `tabs` every new leaf of a pane that still has the one `stored` shows it in. A window that
/// was away names a pane by an id from before a restart, beside the tab it was moved to since. The place
/// the daemon gave a pane is no such move: it gives way to the tab of the window.
fn keep_one_leaf(
    stored: &[SharedTab],
    tabs: &mut Vec<SharedTab>,
    records: &BTreeMap<String, PaneRecord>,
) {
    let leaves_of = |tabs: &[SharedTab]| {
        let mut leaves = Vec::new();
        for tab in tabs {
            let mut left: Vec<_> = tab.pane_tree.iter().collect();
            while let Some(pane) = left.pop() {
                match pane {
                    SharedPane::Split { first, second, .. } => left.extend([&**first, &**second]),
                    SharedPane::Leaf {
                        leaf_id,
                        backend_session_id,
                        ..
                    } if !backend_session_id.is_empty() => {
                        let pane = current_id_in(records, backend_session_id);
                        leaves.push((pane, (tab.id.clone(), leaf_id.clone())));
                    }
                    SharedPane::Leaf { .. } => {}
                }
            }
        }
        leaves
    };
    let before: HashSet<_> = leaves_of(stored).into_iter().collect();
    let is_placed = |(tab, leaf): &(String, String)| {
        leaf.strip_prefix(OWNER_LEAF)
            .is_some_and(|session| tab.strip_prefix(OWNER_TAB) == Some(session))
    };
    let leaves = leaves_of(tabs);
    let (mut kept, mut kept_by_window, mut brought_by_window) =
        (HashSet::new(), HashSet::new(), HashSet::new());
    for entry in &leaves {
        let (pane, leaf) = entry;
        if before.contains(entry) {
            kept.insert(pane.clone());
        }
        if !is_placed(leaf) {
            if before.contains(entry) {
                kept_by_window.insert(pane.clone());
            } else {
                brought_by_window.insert(pane.clone());
            }
        }
    }
    let spare: HashSet<_> = leaves
        .into_iter()
        .filter(|entry| {
            let (pane, leaf) = entry;
            if brought_by_window.contains(pane) && !kept_by_window.contains(pane) {
                is_placed(leaf)
            } else {
                kept.contains(pane) && !before.contains(entry)
            }
        })
        .map(|(_, leaf)| leaf)
        .collect();
    if spare.is_empty() {
        return;
    }
    remove_leaves_where(tabs, &|tab_id, leaf_id, _| {
        spare.contains(&(tab_id.to_owned(), leaf_id.to_owned()))
    });
}

/// Leaves each pane of `tabs`, which are about to replace `stored` in the document `key`, in one
/// worktree of its project. The daemon places a pane where its shell runs, before a desktop that
/// saved a tab for it in another worktree can publish that. The leaf of a window stays, with the
/// name and the split of its tab; of two leaves of the daemon the one added now does.
pub(crate) fn keep_one_place(
    file: &mut PaneLayouts,
    key: &LayoutKey,
    stored: &[SharedTab],
    tabs: &mut Vec<SharedTab>,
    records: &BTreeMap<String, PaneRecord>,
) {
    keep_one_leaf(stored, tabs, records);
    if key.1.is_none() || file.unlisted.contains(key) {
        return;
    }
    let unlisted = &file.unlisted;
    let (placed, before) = (PanesOf::new(tabs, records), PanesOf::new(stored, records));
    let mut elsewhere = HashSet::new();
    for layout in file.layouts.iter_mut().filter(|layout| {
        layout.workspace_id == key.0
            && layout.worktree_key.is_some()
            && layout.worktree_key != key.1
            && !unlisted.iter().any(|gone| is_layout_of(layout, gone))
    }) {
        let there = PanesOf::new(&layout.tabs, records);
        let gone = |id: &str| {
            let id = current_id_in(records, id);
            let is_new = placed.daemon.contains(&id) && !before.daemon.contains(&id);
            there.daemon.contains(&id) && (placed.window.contains(&id) || is_new)
        };
        if there.daemon.iter().any(|id| gone(id)) {
            remove_leaves(&mut layout.tabs, &gone);
            layout.revision = layout.revision.saturating_add(1);
        }
        elsewhere.extend(there.window);
    }
    remove_leaves(tabs, &|id| {
        let id = current_id_in(records, id);
        placed.daemon.contains(&id) && elsewhere.contains(&id)
    });
}

/// Takes the daemon's tab of a pane away wherever a leaf of a window shows it in another document.
/// Whether there was one.
pub(super) fn keep_each_in_one_place(
    file: &mut PaneLayouts,
    records: &BTreeMap<String, PaneRecord>,
) -> bool {
    let mut by_windows: HashSet<(String, String)> = HashSet::new();
    let mut by_daemon: Vec<(String, String)> = Vec::new();
    for layout in file.seen_documents() {
        let panes = PanesOf::new(&layout.tabs, records);
        let named = |id| (layout.workspace_id.clone(), id);
        by_windows.extend(panes.window.into_iter().map(named));
        by_daemon.extend(panes.daemon.into_iter().map(named));
    }
    if !by_daemon.iter().any(|pane| by_windows.contains(pane)) {
        return false;
    }
    let unlisted = &file.unlisted;
    for layout in &mut file.layouts {
        let key = (layout.workspace_id.clone(), layout.worktree_key.clone());
        if key.1.is_none() || unlisted.contains(&key) {
            continue;
        }
        let there = PanesOf::new(&layout.tabs, records);
        let gone = |id: &str| {
            let id = current_id_in(records, id);
            there.daemon.contains(&id) && by_windows.contains(&(key.0.clone(), id))
        };
        if there.daemon.iter().any(|id| gone(id)) {
            remove_leaves(&mut layout.tabs, &gone);
            layout.revision = layout.revision.saturating_add(1);
        }
    }
    true
}

/// Moves the tabs of the document `from` into `to`, which is the one of the same worktree. A tab both
/// have stays as it is in `to`, and a pane that a window placed in either keeps that tab. What one
/// document cannot hold is kept beside it, until there is room. `None` when nothing could move.
pub(super) fn join_documents(
    file: &mut PaneLayouts,
    from: &LayoutKey,
    to: &LayoutKey,
    records: &BTreeMap<String, PaneRecord>,
) -> Option<SharedLayout> {
    let position = |file: &PaneLayouts, key: &LayoutKey| {
        let mut layouts = file.layouts.iter();
        layouts.position(|layout| is_layout_of(layout, key))
    };
    let old = file.layouts[position(file, from)?].clone();
    let current = position(file, to)
        .map(|at| file.layouts[at].clone())
        .unwrap_or_else(|| SharedLayout::empty_for(&to.0, to.1.as_deref()));
    let (here, there) = (
        PanesOf::new(&current.tabs, records),
        PanesOf::new(&old.tabs, records),
    );
    let mut tabs = current.tabs.clone();
    remove_leaves(&mut tabs, &|id| {
        let id = current_id_in(records, id);
        here.daemon.contains(&id) && there.window.contains(&id)
    });
    let mut moved = old.tabs;
    remove_leaves(&mut moved, &|id| {
        let id = current_id_in(records, id);
        // It was closed for good while nothing wrote this document.
        let is_closed = records.get(&id).is_some_and(|record| record.remove_panes);
        is_closed
            || here.window.contains(&id)
            || (here.daemon.contains(&id) && !there.window.contains(&id))
    });
    let count = moved.len();
    let mut rest = Vec::new();
    for mut tab in moved {
        let own = tab.id.clone();
        let mut copy = 1;
        let is_there = |id: &str| tabs.iter().any(|other| other.id == id);
        if tab.pane_tree.is_none() && is_there(&own) {
            continue;
        }
        if !rest.is_empty() {
            rest.push(tab);
            continue;
        }
        while is_there(&tab.id) {
            copy += 1;
            tab.id = format!("{own}-{copy}");
        }
        tabs.push(tab);
        if !validate_layout_tabs(&tabs) {
            rest.extend(tabs.pop().map(|tab| SharedTab { id: own, ..tab }));
        }
    }
    let kept = rest_of(to);
    if from == &kept && count > 0 && rest.len() == count {
        return None;
    }
    file.layouts.retain(|layout| !is_layout_of(layout, from));
    if !rest.is_empty() {
        tracing::info!(tabs = rest.len(), "A layout has no room for older tabs yet");
        match position(file, &kept) {
            Some(at) => file.layouts[at].tabs.extend(rest),
            None => file.layouts.push(SharedLayout {
                start_id: Some(new_layout_start()),
                revision: 1,
                tabs: rest,
                ..SharedLayout::empty_for(&kept.0, kept.1.as_deref())
            }),
        }
        file.unlisted.insert(kept);
    }
    keep_one_place(file, to, &current.tabs, &mut tabs, records);
    // A document that only changes its key stays the same one to its clients.
    let start_id = match position(file, to) {
        Some(_) => current.start_id.clone(),
        None => old.start_id,
    };
    let joined = SharedLayout {
        start_id,
        // Later than both, so that a client of either reads it.
        revision: current.revision.max(old.revision).saturating_add(1),
        tabs,
        ..current
    };
    match position(file, to) {
        Some(at) => file.layouts[at] = joined.clone(),
        None => file.layouts.push(joined.clone()),
    }
    Some(joined)
}

/// Whether the pane is there, or may be again, and no layout shows it yet.
fn waits_for_tab(record: &PaneRecord) -> bool {
    record.tab == Some(PaneTab::Awaited)
        && matches!(record.state, PaneState::Running | PaneState::Closing)
        && !is_background(record)
}

/// Adds a tab for each of `panes` that has none in `tabs` yet, up to the limit of a document. Returns
/// the panes that got one.
fn add_owner_tabs(tabs: &mut Vec<SharedTab>, panes: &[&PaneRecord]) -> Vec<String> {
    let mut added = Vec::new();
    for pane in panes {
        if tabs.len() >= MAX_SHARED_LAYOUT_TABS {
            tracing::debug!(
                session_id = pane.session_id,
                "The shared layout has no room for another tab"
            );
            break;
        }
        let mut tab = owner_tab(pane);
        if !validate_layout_tabs(std::slice::from_ref(&tab)) {
            tracing::warn!(session_id = pane.session_id, "No tab can show this pane");
            continue;
        }
        // A split may have kept the tab of a pane that was taken out of it.
        let own = tab.id.clone();
        let mut copy = 1;
        while tabs.iter().any(|other| other.id == tab.id) {
            copy += 1;
            tab.id = format!("{own}-{copy}");
        }
        tabs.push(tab);
        added.push(pane.session_id.clone());
    }
    added
}

impl DaemonSessionService {
    /// Places new panes that no layout names: at once those that no desktop opened, the others after
    /// the time their desktop has to place them beside the panes it knows.
    pub(crate) async fn place_when_due(service: Weak<Self>, session_ids: Vec<String>) {
        let (unclaimed, claimed): (Vec<_>, Vec<_>) = match service.upgrade() {
            Some(service) => session_ids
                .into_iter()
                .filter_map(|id| service.pane_records.get(&id))
                .filter(|record| record.tab == Some(PaneTab::Awaited))
                .partition(|record| record.unclaimed),
            None => return,
        };
        let ids = |records: Vec<PaneRecord>| -> Vec<String> {
            records.into_iter().map(|it| it.session_id).collect()
        };
        let claimed = ids(claimed);
        tokio::join!(
            Self::place_until_tabbed(service.clone(), ids(unclaimed)),
            async {
                if !claimed.is_empty() {
                    // The wait must not keep a daemon that stops alive.
                    tokio::time::sleep(Duration::from_millis(TAB_GRACE_MS)).await;
                    Self::place_until_tabbed(service.clone(), claimed).await;
                }
            }
        );
    }

    /// Tries again after a failure, with a growing delay and when a worktree of one of the panes'
    /// projects changed, for as long as one of them waits for a tab.
    async fn place_until_tabbed(service: Weak<Self>, session_ids: Vec<String>) {
        let Some((mut turns, mut records, mut worktrees)) = service.upgrade().map(|service| {
            let turn = |id: &String| service.pane_records.begin_placing(id);
            (
                session_ids.iter().filter_map(turn).collect::<Vec<_>>(),
                service.pane_records.subscribe(),
                service.workspace_service.subscribe_worktree_changes(),
            )
        }) else {
            return;
        };
        let mut delay = FIRST_PLACEMENT_RETRY;
        loop {
            let projects: HashSet<String> = match service.upgrade() {
                Some(service) if !turns.is_empty() && !service.pane_records.is_stopping() => {
                    let ids: Vec<_> = turns.iter().map(|turn| turn.session_id.clone()).collect();
                    let waiting = service.place_awaited_panes(&ids).await;
                    turns.retain(|turn| waiting.contains(&turn.session_id));
                    let record = |id: &String| service.pane_records.get(id);
                    let waiting = waiting.iter().filter_map(record);
                    waiting.map(|record| record.workspace_id).collect()
                }
                _ => return,
            };
            if turns.is_empty() {
                return;
            }
            let due = Instant::now() + delay;
            loop {
                tokio::select! {
                    changed = worktrees.recv() => match changed {
                        Ok(change) if !projects.contains(&change.workspace_id) => {}
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => break,
                        Err(broadcast::error::RecvError::Closed) => return,
                    },
                    changed = records.changed() => {
                        let Some(service) = service.upgrade().filter(|_| changed.is_ok()) else {
                            return;
                        };
                        turns.retain(|turn| {
                            let record = service.pane_records.get(&turn.session_id);
                            record.as_ref().is_some_and(waits_for_tab)
                        });
                        if turns.is_empty() {
                            return;
                        }
                    }
                    () = tokio::time::sleep_until(due) => {
                        delay = (delay * 2).min(MAX_PLACEMENT_RETRY);
                        break;
                    }
                }
            }
        }
    }

    /// Gives a running pane a tab again when a write took its last leaf out of the documents and
    /// none names it after the grace period. Only a close with `removePanes` is a person's close: a
    /// window that saves an older list, or moves a tab to another document, closes nothing.
    pub async fn place_dropped_panes(
        service: Weak<Self>,
        mut changes: broadcast::Receiver<LayoutChange>,
    ) {
        let grace = Duration::from_millis(TAB_GRACE_MS);
        // Each with when it is due and the document that showed it.
        let mut dropped: HashMap<String, (Instant, LayoutKey)> = HashMap::new();
        // When to look at every pane, because a change was missed.
        let mut all: Option<Instant> = None;
        loop {
            let next = dropped.values().map(|(due, _)| *due).chain(all).min();
            tokio::select! {
                change = changes.recv() => match change {
                    Ok(change) => {
                        // Its project was removed: nobody waits for the tab any more.
                        if change.revision == 0 {
                            dropped.retain(|_, (_, (workspace_id, _))| {
                                change.workspace_id.as_ref() != Some(workspace_id)
                            });
                        }
                        let due = Instant::now() + grace;
                        let shown = change.dropped.into_iter();
                        dropped.extend(shown.map(|(id, document)| (id, (due, document))));
                    }
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        tracing::warn!(missed, "Missed which panes the shared layouts dropped");
                        all = Some(Instant::now() + grace);
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                },
                () = tokio::time::sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => {
                    // The wait must not keep a daemon that stops alive.
                    let Some(live) = service.upgrade() else {
                        return;
                    };
                    let now = Instant::now();
                    let mut due = HashMap::new();
                    dropped.retain(|id, (at, document)| {
                        let waits = *at > now;
                        if !waits {
                            due.insert(live.pane_records.current_id(id), Some(document.clone()));
                        }
                        waits
                    });
                    let mut untabbed = live.await_missing_tabs(Some(due)).await;
                    if all.is_some_and(|at| at <= now) {
                        all = None;
                        untabbed.extend(live.await_missing_tabs(None).await);
                    }
                    if !untabbed.is_empty() {
                        ferryx_foundation::task::spawn(Self::place_until_tabbed(
                            service.clone(),
                            untabbed,
                        ));
                    }
                }
            }
        }
    }

    /// Makes the running panes that no document names wait for a tab, `only` these when given, each
    /// with the document that showed it where that is known, and returns them. A pane whose project
    /// is gone, that people do not see, or whose layouts another daemon keeps gets none from here.
    pub(super) async fn await_missing_tabs(
        &self,
        only: Option<HashMap<String, Option<LayoutKey>>>,
    ) -> Vec<String> {
        let (recorder, workspaces) = (
            Arc::clone(&self.pane_records),
            Arc::clone(&self.workspace_service),
        );
        let found = ferryx_foundation::task::spawn_blocking(move || {
            let catalog = workspaces.catalog();
            let is_known = |record: &PaneRecord| {
                crate::ssh::projects::is_remote(&record.workspace_id)
                    || catalog
                        .as_ref()
                        .is_ok_and(|catalog| project_root(catalog, &record.workspace_id).is_some())
            };
            let shown_in = |record: &PaneRecord| match &only {
                Some(only) => only.get(&record.session_id).cloned(),
                None => Some(None),
            };
            let untabbed = recorder.untabbed().into_iter().filter(|it| is_known(it));
            untabbed
                .filter_map(|record| shown_in(&record).map(|document| (record, document)))
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_else(|error| {
            tracing::error!(%error, "Looking for panes without a tab failed");
            Vec::new()
        });
        let mut untabbed = Vec::new();
        let mut last_shown = HashMap::new();
        for (record, document) in found {
            if self.shown_to_people(&record.session_id)
                && self.keeps_layouts_of(&record.workspace_id).await == Some(true)
            {
                if let Some((workspace_id, Some(key))) = document {
                    if workspace_id == record.workspace_id {
                        last_shown.insert(record.session_id.clone(), key);
                    }
                }
                untabbed.push(record.session_id);
            }
        }
        if !untabbed.is_empty() {
            self.pane_records
                .await_tabs(untabbed.clone(), last_shown)
                .await;
        }
        untabbed
    }

    /// `false` when the pane still waits for a tab.
    #[cfg(feature = "test-support")]
    pub async fn place_awaited_pane(&self, session_id: &str) -> bool {
        let panes = [session_id.to_owned()];
        self.place_awaited_panes(&panes).await.is_empty()
    }

    /// Gives these panes their tabs, in one write for each document. Returns those that still wait
    /// because they could not be placed: another try, or a desktop that opens their worktree, gives
    /// them one.
    async fn place_awaited_panes(&self, session_ids: &[String]) -> HashSet<String> {
        let mut projects: BTreeMap<String, Vec<PaneRecord>> = BTreeMap::new();
        for id in session_ids {
            let record = self.pane_records.get(id).filter(waits_for_tab);
            if let Some(record) = record.filter(|record| record.state == PaneState::Running) {
                let panes = projects.entry(record.workspace_id.clone()).or_default();
                panes.push(record);
            }
        }
        for (workspace_id, panes) in projects {
            match self.keeps_layouts_of(&workspace_id).await {
                Some(true) => {
                    for (key, ids) in self.placement_keys(&workspace_id, panes).await {
                        let document = self.document_of(&workspace_id, Some(&key)).await;
                        self.add_tabs(document, ids).await;
                    }
                }
                // The daemon that keeps them places its own panes.
                Some(false) => {
                    let ids = panes.into_iter().map(|record| record.session_id);
                    self.pane_records.stop_awaiting(ids.collect()).await;
                }
                None => {}
            }
        }
        let waits = |id: &&String| {
            self.pane_records
                .get(id)
                .is_some_and(|it| waits_for_tab(&it))
        };
        session_ids.iter().filter(waits).cloned().collect()
    }

    /// Writes a tab for each of these panes into one document. Whether a pane still needs one is
    /// decided with every other writer held off: a window may have named it meanwhile, also in
    /// another document, or it may have ended.
    async fn add_tabs(&self, document: LayoutKey, session_ids: Vec<String>) {
        let (workspace_id, key) = &document;
        if self.recovery_unopened() || !self.note_local_layout(workspace_id, key.as_deref()).await {
            return;
        }
        let store = Arc::clone(&self.pane_continuity);
        let recorder = Arc::clone(&self.pane_records);
        let recency = Arc::clone(&self.layout_recency);
        let metadata = Arc::clone(&self.session_metadata);
        let terminals = Arc::clone(&self.terminal_service);
        let generation = self.layout_generation.clone();
        let written = ferryx_foundation::task::spawn_blocking(move || {
            let mut named = Vec::new();
            let written = store.update_layouts_evicting(|file| {
                // Only locks that nobody holds while waiting for this file are taken here.
                let records = recorder.view();
                let shown = named_sessions(file, &records);
                let (tabbed, tabless): (Vec<_>, Vec<_>) = session_ids
                    .iter()
                    .filter_map(|id| records.get(id))
                    .partition(|record| shown.contains(&record.session_id));
                named.extend(tabbed.iter().map(|record| record.session_id.clone()));
                let still_needs = |record: &&PaneRecord| {
                    record.tab == Some(PaneTab::Awaited)
                        && record.state == PaneState::Running
                        && !record.remove_panes
                };
                let tabless: Vec<_> = tabless.into_iter().filter(still_needs).collect();
                let position = file
                    .layouts
                    .iter()
                    .position(|layout| is_layout_of(layout, &document));
                let mut next = match position {
                    Some(index) => file.layouts[index].clone(),
                    None => SharedLayout::empty_for(&document.0, document.1.as_deref()),
                };
                let added = add_owner_tabs(&mut next.tabs, &tabless);
                if added.is_empty() {
                    return Err(());
                }
                let eviction =
                    eviction_for(file, position, &store, &recency, &metadata, &terminals);
                if eviction.as_ref().is_some_and(|it| it.shows_open) {
                    tracing::debug!("Every shared layout shows an open pane");
                    return Err(());
                }
                // One revision for each tab: that is how a desktop of an earlier version tells a
                // document that only the daemon wrote.
                next.revision = next.revision.saturating_add(added.len() as u64);
                let evicted = store_bucket(file, position, next, eviction, &recency);
                touch_layout(&recency, document.clone());
                Ok((added, evicted))
            });
            if matches!(written, Ok(Ok(_))) {
                bump_layout_generation(&generation);
            }
            written.map(|added| {
                named.extend(added.unwrap_or_default());
                named
            })
        })
        .await;
        match written {
            Ok(Ok(tabbed)) => {
                self.pane_records
                    .stop_awaiting(tabbed.into_iter().collect())
                    .await;
            }
            Ok(Err(error)) => tracing::warn!(%error, "Could not give a pane its tab"),
            Err(error) => tracing::error!(%error, "Giving panes their tabs failed"),
        }
    }

    /// The document of a pane on an SSH host without Ferryx. Without the worktree it was opened in,
    /// only the main checkout is known by its path here.
    async fn ssh_placement_key(&self, record: &PaneRecord) -> Option<String> {
        let (store, workspace) = (self.ssh_store_path.clone(), record.workspace_id.clone());
        let (project, _) = ferryx_foundation::blocking::run_blocking(move || {
            crate::ssh::projects::resolve(&store, &workspace)
        })
        .await
        .ok()?;
        let platform = project.platform.unwrap_or(RemotePlatform::Posix);
        if let Some(worktree) = &record.worktree {
            let folder = crate::ssh::worktree::remote_ws_segment(&worktree.ws_id).ok()?;
            let path = crate::ssh::worktree::remote_worktree_path(
                platform,
                &project.repo_root,
                &folder,
                &worktree.slug,
            );
            return Some(worktree_layout_key(&path, &record.workspace_id));
        }
        if platform != RemotePlatform::Posix {
            return None;
        }
        let in_main = |part: Component| match part {
            Component::Normal(name) => !is_worktree_dir(&name.to_string_lossy()),
            _ => false,
        };
        target_path(&project.repo_root, &record.cwd)
            .strip_prefix(&project.repo_root)
            .is_ok_and(|inner| inner.components().all(in_main))
            .then(|| "main".to_owned())
    }

    /// Which document of the project each pane belongs to: the one that showed it last, else that of
    /// the worktree it runs in; the main checkout's when that worktree is gone. A pane no worktree is
    /// known for is left out.
    async fn placement_keys(
        &self,
        workspace_id: &str,
        panes: Vec<PaneRecord>,
    ) -> BTreeMap<String, Vec<String>> {
        let mut documents: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut elsewhere = Vec::new();
        let (layouts, records) = (self.pane_continuity.layouts(), self.pane_records.view());
        let is_seen = |key: &String| {
            let document = (workspace_id.to_owned(), Some(key.clone()));
            !layouts.unlisted.contains(&document)
        };
        for pane in panes {
            let last_shown = self.pane_records.last_shown(&pane.session_id).or_else(|| {
                let evicted = layouts.evicted_with(&pane.session_id, &records)?;
                evicted.1.clone().filter(|_| evicted.0 == workspace_id)
            });
            match last_shown.filter(is_seen) {
                Some(key) => documents.entry(key).or_default().push(pane.session_id),
                None => elsewhere.push(pane),
            }
        }
        if crate::ssh::projects::is_remote(workspace_id) {
            for pane in elsewhere {
                match self.ssh_placement_key(&pane).await {
                    Some(key) => {
                        let shown = documents.entry(key).or_default();
                        shown.push(pane.session_id);
                    }
                    None => tracing::debug!(
                        session_id = pane.session_id,
                        "No known worktree holds this pane; it keeps waiting"
                    ),
                }
            }
            return documents;
        }
        if elsewhere.is_empty() {
            return documents;
        }
        let workspaces = self.workspace_service.clone();
        let workspace_id = workspace_id.to_owned();
        let found = ferryx_foundation::task::spawn_blocking(move || {
            let Some(root) = workspaces
                .catalog()
                .ok()
                .and_then(|catalog| project_root(&catalog, &workspace_id))
            else {
                return Vec::new();
            };
            // A folder that is no repository has only its main checkout.
            let manager = workspaces.worktree_manager(&workspace_id, false).ok();
            let listed = manager
                .as_ref()
                .and_then(|manager| manager.list_worktrees().ok())
                .unwrap_or_default();
            let listed: Vec<_> = listed
                .into_iter()
                .map(|worktree| (resolved(&worktree.path), worktree.path))
                .collect();
            let opened_in = |pane: &PaneRecord| {
                let worktree = pane.worktree.as_ref()?;
                manager
                    .as_ref()?
                    .worktree_path_for(&worktree.ws_id, &worktree.slug)
                    .ok()
                    .filter(|path| is_checkout(path) || !root.join(".git").exists())
            };
            let key = |pane: &PaneRecord| match opened_in(pane) {
                Some(path) => worktree_layout_key(&path.to_string_lossy(), &workspace_id),
                None => worktree_key(&workspace_id, &root, &listed, Path::new(&pane.cwd)),
            };
            let keyed = elsewhere.into_iter().map(|pane| (key(&pane), pane));
            keyed.map(|(key, pane)| (key, pane.session_id)).collect()
        })
        .await
        .unwrap_or_else(|error| {
            tracing::error!(%error, "Looking for the worktrees of panes failed");
            Vec::new()
        });
        for (key, session_id) in found {
            documents.entry(key).or_default().push(session_id);
        }
        documents
    }
}
