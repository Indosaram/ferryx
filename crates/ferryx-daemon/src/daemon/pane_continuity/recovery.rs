//! What this start does about the panes of an earlier daemon, decided before any client is
//! accepted: which records are lost, which ids replace them, what the layouts then show, and which
//! spawn claims the daemon holds for them. No process is started here; the queued restores are
//! taken from [`RecoveryPlan`].
//!
//! The records are written first, with each lost pane's `replacementId`, then the layouts. Every
//! start applies all recorded replacements to the layouts again, which repairs a crash between the
//! two writes.

use super::records::{current_id_in, RestoreSpawn};
use super::store::{
    PaneContinuity, PaneContinuityStore, PaneKind, PaneProcess, PaneRecord, PaneRecords,
    PaneRecordsHeader, PaneState, PaneStoreError,
};
use crate::daemon::protocol::{PaneContinuityState, TerminalStartup};
use crate::daemon::session_service::{DaemonSessionService, SpawnClaim, SpawnClaimKeys, SpawnClaims};
use crate::remote::machine_protocol::{SharedPane, SharedTab};
use parking_lot::Mutex;
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    convert::Infallible,
    path::Path,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

/// An exit this close before a shutdown or reboot is taken to be caused by it.
const SHUTDOWN_WINDOW_MS: u64 = 30_000;
/// Boot times further apart than this name different boots; platforms report them with jitter.
const BOOT_TIME_JITTER_MS: u64 = 10_000;
/// A restored pane that lived this long starts counting attempts again.
const SURVIVAL_MS: u64 = 10 * 60 * 1000;
/// Restores without surviving [`SURVIVAL_MS`] after which only the user starts one.
pub const MAX_RESTORE_ATTEMPTS: u32 = 2;

pub const REASON_WORKSPACE_MISSING: &str = "workspaceMissing";
pub const REASON_WORKTREE_MISSING: &str = "worktreeMissing";
pub const REASON_PROCESS_SURVIVED: &str = "processSurvived";
pub const REASON_AGENT_NOT_RESUMABLE: &str = "agentNotResumable";
pub const REASON_ENDED_AT_SHUTDOWN: &str = "endedAtShutdown";
pub const REASON_ATTEMPTS_EXHAUSTED: &str = "restoreAttemptsExhausted";
pub const REASON_NO_RECORD: &str = "noRecord";

/// One pane the daemon is going to bring back, with the spawn claim held for it. Dropping it
/// releases the claim.
pub struct QueuedRestore {
    pub restore: RestoreSpawn,
    /// The record as planned: cwd, size, account, worktree, kind and provider session.
    pub record: PaneRecord,
    /// `AgentResume` for an agent pane, `None` for a shell.
    pub startup: Option<TerminalStartup>,
    /// `None` when an earlier pane of the plan holds the same conversation.
    pub(crate) claim: Option<SpawnClaim>,
}

/// The queued restores of this start, and the layout leaves no record or session explains.
#[derive(Default)]
pub struct RecoveryPlan {
    queue: Mutex<VecDeque<QueuedRestore>>,
    orphans: Mutex<HashSet<String>>,
    /// Held over one user retry, so two retries of a pane give one session.
    pub(super) retry: tokio::sync::Mutex<()>,
}

impl RecoveryPlan {
    /// The next pane to restore, in replaced-id order.
    pub fn take_next(&self) -> Option<QueuedRestore> {
        self.queue.lock().pop_front()
    }

    pub(super) fn orphan_ids(&self) -> Vec<String> {
        self.orphans.lock().iter().cloned().collect()
    }

    pub(super) fn forget_orphan(&self, session_id: &str) {
        self.orphans.lock().remove(session_id);
    }

    /// What a session row says about a layout leaf that has no record: interrupted, and left to
    /// the client's Retry.
    pub fn orphan_continuity(
        &self,
        session_id: &str,
    ) -> Option<crate::daemon::protocol::PaneContinuity> {
        self.orphans
            .lock()
            .contains(session_id)
            .then(|| crate::daemon::protocol::PaneContinuity {
                state: PaneContinuityState::Interrupted,
                owned: false,
                recovered_from: None,
                reason: Some(REASON_NO_RECORD.into()),
            })
    }
}

enum Workspace {
    Present,
    Missing(&'static str),
}

/// What the planner knows about this start besides the record itself.
struct Evidence {
    handover: bool,
    /// When the previous daemon entered shutdown.
    stopped_at_ms: Option<u64>,
    /// This boot, when the previous daemon ran under another one.
    rebooted_at_ms: Option<u64>,
    now_ms: u64,
}

impl Evidence {
    fn ended_at_shutdown(&self, at_ms: u64) -> bool {
        [self.stopped_at_ms, self.rebooted_at_ms]
            .into_iter()
            .flatten()
            .any(|end| at_ms <= end && end - at_ms < SHUTDOWN_WINDOW_MS)
    }
}

enum Verdict {
    Keep,
    /// Restore under a new id, or under the record's own id when `reuse_id`.
    Restore { reuse_id: bool },
}

pub(super) fn process_alive(process: &PaneProcess) -> bool {
    ferryx_foundation::util::process_start_time(process.pid)
        .is_some_and(|started| process.start_time.is_none_or(|recorded| recorded == started))
}

/// Whether the daemon can bring the pane back itself. An agent it cannot prove the working
/// directory of is left to the client path.
pub(super) fn resumable(record: &PaneRecord) -> bool {
    record.kind == PaneKind::Shell
        || (record
            .provider_session
            .as_ref()
            .is_some_and(|provider| provider.transcript_path.is_none())
            && record
                .agent_type
                .as_deref()
                .is_some_and(crate::terminal::resume_cwd::machine_spawn_admits_agent))
}

/// Leaves the pane without a process until the user retries it.
pub(super) fn park(record: &mut PaneRecord, state: PaneContinuityState, reason: &str) {
    record.state = PaneState::NotRunning;
    record.continuity = PaneContinuity {
        state,
        reason: Some(reason.into()),
    };
}

/// An agent that quit because the machine was going down is still the pane's agent.
fn restore_ended_agent(record: &mut PaneRecord, evidence: &Evidence) -> bool {
    let ended = record.kind == PaneKind::Shell
        && record.agent_type.is_some()
        && record
            .agent_ended_at_ms
            .is_some_and(|at| evidence.ended_at_shutdown(at));
    if ended {
        record.kind = PaneKind::Agent;
        record.agent_ended_at_ms = None;
    }
    ended
}

/// Applies the loss rules to one record that no live session stands behind.
fn classify(
    record: &mut PaneRecord,
    evidence: &Evidence,
    workspace: impl FnOnce(&PaneRecord) -> Workspace,
) -> Verdict {
    match record.state {
        PaneState::Closing => {
            record.state = PaneState::Closed;
            return Verdict::Keep;
        }
        PaneState::Closed => return Verdict::Keep,
        PaneState::Exited => {
            if !evidence.handover
                && record.exit_code != Some(0)
                && evidence.ended_at_shutdown(record.updated_at_ms)
            {
                restore_ended_agent(record, evidence);
                park(record, PaneContinuityState::Interrupted, REASON_ENDED_AT_SHUTDOWN);
            }
            return Verdict::Keep;
        }
        PaneState::Running | PaneState::Restoring => {}
        PaneState::Hibernated | PaneState::NotRunning => {
            if let Workspace::Missing(reason) = workspace(record) {
                park(record, PaneContinuityState::Failed, reason);
            }
            return Verdict::Keep;
        }
    }
    let alive = record.processes.iter().any(process_alive);
    // A handover only continues the restores its predecessor had not started.
    if evidence.handover && (record.state != PaneState::Restoring || alive) {
        return Verdict::Keep;
    }
    if record.continuity.reason.as_deref()
        == Some(crate::daemon::pane_continuity::generation::OLDER_VERSION_RAN)
    {
        record.state = PaneState::NotRunning;
        return Verdict::Keep;
    }
    if alive {
        park(record, PaneContinuityState::Interrupted, REASON_PROCESS_SURVIVED);
        return Verdict::Keep;
    }
    if restore_ended_agent(record, evidence) {
        park(record, PaneContinuityState::Interrupted, REASON_ENDED_AT_SHUTDOWN);
        return Verdict::Keep;
    }
    if let Workspace::Missing(reason) = workspace(record) {
        park(record, PaneContinuityState::Failed, reason);
        return Verdict::Keep;
    }
    if !resumable(record) {
        park(record, PaneContinuityState::Interrupted, REASON_AGENT_NOT_RESUMABLE);
        return Verdict::Keep;
    }
    let never_started = record.state == PaneState::Restoring
        && record.processes.is_empty()
        && record.last_attempt_at_ms.is_none();
    // A handover takes the planned id and attempt count over as they are.
    if evidence.handover {
        return Verdict::Restore { reuse_id: true };
    }
    let end = evidence
        .stopped_at_ms
        .or(evidence.rebooted_at_ms)
        .unwrap_or(evidence.now_ms);
    if record
        .last_attempt_at_ms
        .is_some_and(|started| end.saturating_sub(started) >= SURVIVAL_MS)
    {
        record.attempts = 0;
    } else if record.attempts >= MAX_RESTORE_ATTEMPTS {
        park(record, PaneContinuityState::Failed, REASON_ATTEMPTS_EXHAUSTED);
        return Verdict::Keep;
    }
    Verdict::Restore {
        reuse_id: never_started,
    }
}

/// Marks the pane of `id` as restoring, under a new id unless `reuse_id`, and returns that id.
pub(super) fn file_restore(
    file: &mut PaneRecords,
    id: &str,
    reuse_id: bool,
    now_ms: u64,
) -> Option<String> {
    let mut next = file.records.get(id)?.clone();
    let next_id = if reuse_id {
        id.to_string()
    } else {
        uuid::Uuid::new_v4().to_string()
    };
    next.session_id.clone_from(&next_id);
    next.client_request_id = format!("pane-restore-{next_id}");
    next.state = PaneState::Restoring;
    next.continuity = PaneContinuity {
        state: PaneContinuityState::Restoring,
        reason: None,
    };
    next.updated_at_ms = now_ms;
    if !reuse_id {
        next.processes.clear();
        next.last_attempt_at_ms = None;
        next.recovered_from = Some(id.to_string());
        // Earlier ids of this pane point straight at the new one.
        for earlier in file.records.values_mut() {
            if earlier.replacement_id.as_deref() == Some(id) {
                earlier.replacement_id = Some(next_id.clone());
            }
        }
        if let Some(replaced) = file.records.get_mut(id) {
            replaced.state = PaneState::Restoring;
            replaced.updated_at_ms = now_ms;
            replaced.replacement_id = Some(next_id.clone());
        }
    }
    file.records.insert(next_id.clone(), next);
    Some(next_id)
}

/// Classifies every record and allocates the replacements. Returns the ids to restore.
fn plan_records(
    file: &mut PaneRecords,
    evidence: &Evidence,
    held: &HashSet<String>,
    workspace: &dyn Fn(&PaneRecord) -> Workspace,
) -> Vec<String> {
    let mut queued = Vec::new();
    let ids: Vec<String> = file.records.keys().cloned().collect();
    for id in ids {
        let Some(record) = file.records.get_mut(&id) else {
            continue;
        };
        // A replaced record only maps its id; a held one is alive here or in an older daemon.
        if record.replacement_id.is_some() || held.contains(&id) {
            continue;
        }
        let before = record.clone();
        let verdict = classify(record, evidence, workspace);
        if *record != before {
            record.updated_at_ms = evidence.now_ms;
        }
        let Verdict::Restore { reuse_id } = verdict else {
            continue;
        };
        queued.extend(file_restore(file, &id, reuse_id, evidence.now_ms));
    }
    // The ids of a pane that ended are settled with it, so they age out together.
    let settled: Vec<String> = file
        .records
        .iter()
        .filter(|(id, record)| {
            record.replacement_id.is_some()
                && record.state != PaneState::Closed
                && file
                    .records
                    .get(&current_id_in(&file.records, id))
                    .is_some_and(|current| {
                        matches!(current.state, PaneState::Closed | PaneState::Exited)
                    })
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in settled {
        if let Some(record) = file.records.get_mut(&id) {
            record.state = PaneState::Closed;
            record.updated_at_ms = evidence.now_ms;
        }
    }
    queued
}

pub(super) fn for_each_leaf(pane: &mut SharedPane, visit: &mut impl FnMut(&mut SharedPane)) {
    match pane {
        SharedPane::Leaf { .. } => visit(pane),
        SharedPane::Split { first, second, .. } => {
            for_each_leaf(first, visit);
            for_each_leaf(second, visit);
        }
    }
}

/// Makes every leaf that names a replaced id name the current one.
pub(crate) fn name_current_ids(tabs: &mut [SharedTab], records: &BTreeMap<String, PaneRecord>) {
    for tree in tabs.iter_mut().filter_map(|tab| tab.pane_tree.as_mut()) {
        for_each_leaf(tree, &mut |leaf| {
            if let SharedPane::Leaf {
                backend_session_id, ..
            } = leaf
            {
                if records.contains_key(backend_session_id.as_str()) {
                    *backend_session_id = current_id_in(records, backend_session_id);
                }
            }
        });
    }
}

/// `pane` without the leaves of closed and exited panes; the sibling takes a removed leaf's place.
fn without_ended(pane: SharedPane, records: &BTreeMap<String, PaneRecord>) -> Option<SharedPane> {
    match pane {
        SharedPane::Leaf {
            ref backend_session_id,
            ..
        } => match records.get(backend_session_id).map(|record| record.state) {
            Some(state @ (PaneState::Closed | PaneState::Exited)) => {
                tracing::info!(
                    session_id = %backend_session_id,
                    ?state,
                    "Removed an ended pane from the shared layout"
                );
                None
            }
            _ => Some(pane),
        },
        SharedPane::Split {
            direction,
            ratio,
            first,
            second,
        } => match (
            without_ended(*first, records),
            without_ended(*second, records),
        ) {
            (Some(first), Some(second)) => Some(SharedPane::Split {
                direction,
                ratio,
                first: Box::new(first),
                second: Box::new(second),
            }),
            (only, None) | (None, only) => only,
        },
    }
}

fn plan_tabs(tabs: &[SharedTab], records: &BTreeMap<String, PaneRecord>) -> Vec<SharedTab> {
    let mut tabs = tabs.to_vec();
    name_current_ids(&mut tabs, records);
    tabs.into_iter()
        .filter_map(|mut tab| match tab.pane_tree.take() {
            None => Some(tab),
            Some(tree) => {
                tab.pane_tree = Some(without_ended(tree, records)?);
                Some(tab)
            }
        })
        .collect()
}

/// Blocking. Makes every layout name the current ids and drop ended panes, raising the revision
/// of each one that changes.
pub(super) fn rewrite_layouts(store: &PaneContinuityStore) -> Result<(), PaneStoreError> {
    let records = store.records();
    let Ok(()) = store.update_layouts_blocking(|file| {
        for layout in &mut file.layouts {
            let tabs = plan_tabs(&layout.tabs, &records.records);
            if tabs != layout.tabs {
                layout.tabs = tabs;
                layout.revision = layout.revision.saturating_add(1);
            }
        }
        Ok::<_, Infallible>(())
    })?;
    Ok(())
}

/// The terminal leaves of this daemon's own panes that no record explains.
fn unrecorded_leaves(
    store: &PaneContinuityStore,
    records: &BTreeMap<String, PaneRecord>,
    known: &dyn Fn(&str) -> bool,
) -> HashSet<String> {
    let mut found = HashSet::new();
    for layout in &store.layouts().layouts {
        for tree in layout.tabs.iter().filter_map(|tab| tab.pane_tree.as_ref()) {
            for_each_leaf(&mut tree.clone(), &mut |leaf| {
                if let SharedPane::Leaf {
                    backend_session_id,
                    pane_kind,
                    host_id: None,
                    ..
                } = leaf
                {
                    if pane_kind.as_deref().is_none_or(|kind| kind == "terminal")
                        && !backend_session_id.is_empty()
                        && !records.contains_key(backend_session_id.as_str())
                        && !known(backend_session_id)
                    {
                        found.insert(backend_session_id.clone());
                    }
                }
            });
        }
    }
    found
}

/// Takes the claims of one planned restore.
fn queue_restore(claims: &Arc<SpawnClaims>, record: PaneRecord) -> QueuedRestore {
    let startup = match (record.kind, &record.agent_type, &record.provider_session) {
        (PaneKind::Agent, Some(agent_type), Some(provider_session)) => {
            Some(TerminalStartup::AgentResume {
                agent_type: agent_type.clone(),
                provider_session: provider_session.clone(),
            })
        }
        _ => None,
    };
    let keys = |startup: Option<&TerminalStartup>| {
        SpawnClaimKeys::new(
            &record.client_request_id,
            Some(record.session_id.clone()),
            startup,
        )
    };
    // Two panes on one conversation: the first holds it, the second claims when it is spawned,
    // waits for the first and then shows its session.
    let claim = claims.hold(keys(startup.as_ref()));
    QueuedRestore {
        restore: RestoreSpawn {
            session_id: record.session_id.clone(),
            recovered_from: record
                .recovered_from
                .clone()
                .unwrap_or_else(|| record.session_id.clone()),
            attempts: record.attempts,
            continuity: record.continuity.clone(),
            notice: None,
            account_id: None,
        },
        record,
        startup,
        claim,
    }
}

impl DaemonSessionService {
    /// Blocking. A check that fails for another reason than absence leaves the pane to its spawn.
    fn pane_workspace(
        workspaces: &crate::daemon::workspace_service::DaemonWorkspaceService,
        record: &PaneRecord,
    ) -> Workspace {
        if crate::ssh::projects::is_remote(&record.workspace_id) {
            return Workspace::Present;
        }
        let Ok(catalog) = workspaces.catalog() else {
            return Workspace::Present;
        };
        let root = catalog
            .workspaces
            .get(&record.workspace_id)
            .map(|row| row.repo_root.clone())
            .or_else(|| {
                catalog
                    .desktop_local_projects
                    .iter()
                    .flatten()
                    .find(|member| member.workspace_id == record.workspace_id)
                    .map(|member| member.repo_root.clone())
            });
        let gone = |path: &Path| {
            std::fs::metadata(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        };
        if root.as_deref().is_none_or(gone) {
            return Workspace::Missing(REASON_WORKSPACE_MISSING);
        }
        // A pane whose directory is still there needs no repository scan.
        let Some(worktree) = record
            .worktree
            .as_ref()
            .filter(|_| gone(Path::new(&record.cwd)))
        else {
            return Workspace::Present;
        };
        let found = workspaces
            .worktree_manager(&record.workspace_id, false)
            .ok()
            .map(|manager| manager.find_worktree_by_slug(&worktree.ws_id, &worktree.slug));
        match found {
            Some(Ok(None)) => Workspace::Missing(REASON_WORKTREE_MISSING),
            _ => Workspace::Present,
        }
    }

    /// Plans the recovery of this start. Call it after adopted sessions and routes are in place
    /// and before any client is accepted. `previous` is the records header the previous daemon
    /// left, when the generation check could stamp over it. A failed write is logged and nothing
    /// is queued; the next start plans again.
    pub async fn plan_pane_recovery(&self, handover: bool, previous: Option<PaneRecordsHeader>) {
        let store = Arc::clone(&self.pane_continuity);
        let workspaces = Arc::clone(&self.workspace_service);
        let terminals = Arc::clone(&self.terminal_service);
        let router = Arc::clone(&self.session_router);
        let metadata = Arc::clone(&self.session_metadata);
        let claims = Arc::clone(&self.spawn_claims);
        let generation = self.layout_generation.clone();
        let ssh_panes = self.remote_sessions_path.with_file_name("paired_ssh_panes.json");
        let planned = ferryx_foundation::task::spawn_blocking(move || {
            let previous = previous.unwrap_or_else(|| store.records().header.clone());
            let boot = ferryx_foundation::host_boot::host_boot_time_ms();
            let evidence = Evidence {
                handover,
                stopped_at_ms: previous.stopping_at_ms,
                rebooted_at_ms: previous
                    .host_boot_time_ms
                    .zip(boot)
                    .filter(|(before, now)| *now > before.saturating_add(BOOT_TIME_JITTER_MS))
                    .map(|(_, now)| now),
                now_ms: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |elapsed| elapsed.as_millis() as u64),
            };
            let mut held: HashSet<String> = terminals.list_sessions().into_iter().collect();
            for peer in router.legacy_peers() {
                held.extend(peer.session_ids());
            }
            held.extend(metadata.read().keys().cloned());
            held.extend(
                store
                    .records()
                    .records
                    .keys()
                    .filter(|id| terminals.keeper_holds(id))
                    .cloned(),
            );
            let written = store.update_records_blocking(|file| {
                file.header.host_boot_time_ms = boot.or(file.header.host_boot_time_ms);
                let queued = plan_records(file, &evidence, &held, &|record| {
                    Self::pane_workspace(&workspaces, record)
                });
                let records: Vec<PaneRecord> = queued
                    .iter()
                    .filter_map(|id| file.records.get(id).cloned())
                    .collect();
                Ok::<_, Infallible>(records)
            });
            let restores = match written {
                Ok(Ok(restores)) => restores,
                Err(error) => {
                    tracing::warn!(%error, "Could not write the pane recovery plan");
                    return None;
                }
            };
            let records = store.records();
            if let Err(error) = rewrite_layouts(&store) {
                // The records hold the mapping; the next start applies it.
                tracing::warn!(%error, "Could not write the recovered pane layouts");
            }
            generation.send_modify(|value| *value = value.wrapping_add(1));
            let orphans = if handover {
                HashSet::new()
            } else {
                let ssh_panes = crate::daemon::paired_ssh_panes::load(&ssh_panes)
                    .unwrap_or_else(|error| {
                        tracing::warn!(%error, "Could not read the SSH pane records");
                        Default::default()
                    });
                unrecorded_leaves(&store, &records.records, &|id| {
                    held.contains(id)
                        || ssh_panes.contains_key(id)
                        || crate::terminal::paired_runtime::Runtime::owns(id)
                        || terminals.remote().contains(id)
                        || router.is_local_session(id)
                        || router.find_legacy_peer_for_session(id).is_some()
                        || terminals.keeper_holds(id)
                })
            };
            let queue: VecDeque<QueuedRestore> = restores
                .into_iter()
                .map(|record| queue_restore(&claims, record))
                .collect();
            Some((queue, orphans))
        })
        .await;
        match planned {
            Ok(Some((queue, orphans))) => {
                if !queue.is_empty() || !orphans.is_empty() {
                    tracing::info!(
                        restores = queue.len(),
                        unrecorded = orphans.len(),
                        "Planned pane recovery"
                    );
                }
                *self.recovery.queue.lock() = queue;
                *self.recovery.orphans.lock() = orphans;
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "Planning pane recovery failed"),
        }
    }

    /// Spawns a queued restore, which takes over the claim the plan holds for it.
    pub async fn spawn_queued_restore(
        &self,
        queued: QueuedRestore,
        options: crate::daemon::session_service::SpawnOptions,
    ) -> Result<String, crate::daemon::session_service::SpawnError> {
        let QueuedRestore {
            restore,
            record,
            startup,
            claim,
        } = queued;
        crate::daemon::session_service::RESTORE_CLAIM
            .scope(
                Mutex::new(claim),
                self.handle_restore_spawn(
                    restore,
                    &record.client_request_id,
                    &record.workspace_id,
                    options,
                    startup,
                ),
            )
            .await
    }
}
