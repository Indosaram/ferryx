//! Closes of paired sessions that the owner has not answered yet. The intent is on disk before
//! the close is answered, and is sent with one request id until the owner says yes or no. An
//! older daemon never opens the file.

use super::pane_continuity::recovery::remove_leaves;
use super::session_service::{DaemonSessionService, RemoteSnapshotFileLock};
use crate::paired_host::client::{
    ClientError, MachineClient, Operation, OperationRequest, OperationResponse, OperationResult,
};
use crate::remote::machine_protocol::{
    Completeness, LayoutBase, RemoteTerminalTarget, Session, SharedPane, SharedPaneDirection,
    SharedTab,
};
use ferryx_foundation::ipc_error::IpcError;
use ferryx_foundation::scoped_contracts::Epoch;
use ferryx_foundation::worktree_naming::worktree_layout_key;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const FILE_NAME: &str = "paired-close-intents.v1.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloseIntent {
    pub host_id: String,
    pub generation: Epoch,
    pub session_id: String,
    /// Absent for a pane whose target never named its terminal; looked up when it is sent.
    pub target: Option<RemoteTerminalTarget>,
    /// The workspace whose documents show the pane.
    pub workspace_id: Option<String>,
    pub request_id: String,
    /// This daemon's ids for the session: the proxy and the ids it replaced.
    pub local_ids: Vec<String>,
}

impl CloseIntent {
    /// Whether a layout leaf named `id` shows the session being closed.
    pub(super) fn names(&self, id: &str) -> bool {
        id == self.session_id
            || self.local_ids.iter().any(|local| local == id)
            || id == super::ssh_layouts::pending_id(&self.host_id, &self.session_id)
    }
}

/// The outer error is a failed read; the inner one a file this build cannot parse.
fn read(path: &Path) -> Result<serde_json::Result<Vec<CloseIntent>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Ok(Vec::new())),
        Err(error) => Err(format!("PAIRED_CLOSE_READ: {error}")),
    }
}

/// Blocking. A file that cannot be parsed is set aside and read as empty.
pub(super) fn load(path: &Path) -> Result<Vec<CloseIntent>, String> {
    if let Ok(intents) = read(path)? {
        return Ok(intents);
    }
    let _lock = lock(path)?;
    load_locked(path)
}

fn lock(path: &Path) -> Result<RemoteSnapshotFileLock, String> {
    RemoteSnapshotFileLock::acquire(&path.with_extension("lock"))
        .map_err(|error| format!("PAIRED_CLOSE_LOCK: {error}"))
}

/// Reads again under the lock, so that a file another writer has just replaced is not set aside.
fn load_locked(path: &Path) -> Result<Vec<CloseIntent>, String> {
    let problem = match read(path)? {
        Ok(intents) => return Ok(intents),
        Err(problem) => problem,
    };
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    let mut aside = path.as_os_str().to_owned();
    aside.push(format!(".corrupt-{now_ms}"));
    let aside = std::path::PathBuf::from(aside);
    std::fs::rename(path, &aside).map_err(|error| format!("PAIRED_CLOSE_QUARANTINE: {error}"))?;
    tracing::warn!(
        %problem,
        path = %aside.display(),
        "pending close file set aside; starting empty"
    );
    Ok(Vec::new())
}

/// Blocking. Replaces the file atomically under a lock shared with a draining predecessor.
fn update(path: &Path, change: impl FnOnce(&mut Vec<CloseIntent>)) -> Result<(), String> {
    let _lock = lock(path)?;
    let mut intents = load_locked(path)?;
    change(&mut intents);
    ferryx_foundation::remote_paths::write_private_json_unlocked(path, &intents)
        .map_err(|error| format!("PAIRED_CLOSE_WRITE: {error}"))
}

const FORCED_DIAL_GAP: Duration = Duration::from_secs(5);
const SEND_BUDGET: Duration = Duration::from_secs(45);
const CLOSE_ANSWER_BUDGET: Duration = Duration::from_secs(5);
pub const RETRY_MIN: Duration = Duration::from_secs(1);
pub const RETRY_MAX: Duration = Duration::from_secs(60);

/// The owner's row of the intent's session: `Some(None)` when a complete list lacks it, `None`
/// when the owner cannot say.
async fn owner_session(
    service: &crate::paired_host::service::PairedHostService,
    intent: &CloseIntent,
) -> Option<Option<Session>> {
    let listing = OperationRequest {
        host_id: intent.host_id.clone(),
        generation: intent.generation,
        operation: Operation::Sessions { workspace_id: None },
    };
    let answer = MachineClient::new().execute(service, listing).await.ok()?;
    let OperationResult::Sessions(sessions) = answer.result else {
        return None;
    };
    let complete = sessions.completeness == Completeness::Complete;
    let found = sessions
        .sessions
        .into_iter()
        .find(|row| row.target.session_id == intent.session_id);
    (found.is_some() || complete).then_some(found)
}

/// Waits for the next reason to send pending closes: a host contact, a host-list change, or,
/// while intents remain, a timer that backs off. `false` once a signal source is gone.
pub async fn next_attempt<H>(
    delay: &mut Duration,
    waiting: bool,
    contacts: &mut tokio::sync::watch::Receiver<u64>,
    hosts: &mut tokio::sync::watch::Receiver<H>,
    pending: &tokio::sync::Notify,
) -> bool {
    tokio::select! {
        contact = contacts.changed() => {
            *delay = RETRY_MIN;
            contact.is_ok()
        }
        changed = hosts.changed() => {
            *delay = RETRY_MIN;
            changed.is_ok()
        }
        // Nothing waited and no timer runs: a send has just left an intent behind.
        () = pending.notified(), if !waiting => {
            *delay = RETRY_MIN;
            true
        }
        () = tokio::time::sleep(*delay), if waiting => {
            *delay = (*delay * 2).min(RETRY_MAX);
            true
        }
    }
}

/// Closes of one host are sent one at a time; hosts do not wait for each other.
#[derive(Default)]
pub(super) struct CloseGate {
    sending: tokio::sync::Mutex<()>,
    flushing: tokio::sync::Mutex<()>,
    flush_waiting: AtomicBool,
    /// When a send last dialed past the host's offline pause.
    forced: parking_lot::Mutex<Option<std::time::Instant>>,
    /// Why the last send left its intent pending.
    unanswered: parking_lot::Mutex<Option<String>>,
    /// Ends the running send as `SEND_BUDGET` does.
    expired: tokio::sync::Notify,
}

fn shows(tree: &SharedPane, intent: &CloseIntent) -> bool {
    match tree {
        SharedPane::Leaf {
            backend_session_id, ..
        } => intent.names(backend_session_id),
        SharedPane::Split { first, second, .. } => shows(first, intent) || shows(second, intent),
    }
}

/// A view that does not see a hidden leaf saves a tree without it. Puts the tabs of `current`
/// that show one back into `sent`, keeping their shape when that is the only difference.
pub(super) fn restore_hidden(
    sent: &mut Vec<SharedTab>,
    current: &[SharedTab],
    intents: &[CloseIntent],
) {
    let hidden = |id: &str| intents.iter().any(|intent| intent.names(id));
    for (position, tab) in current.iter().enumerate() {
        let Some(tree) = &tab.pane_tree else { continue };
        if !intents.iter().any(|intent| shows(tree, intent)) {
            continue;
        }
        let mut visible = vec![tab.clone()];
        remove_leaves(&mut visible, &hidden);
        let visible = visible.pop().and_then(|tab| tab.pane_tree);
        let mut lost = Vec::new();
        collect_hidden(tree, &hidden, &mut lost);
        let Some(index) = sent.iter().position(|other| other.id == tab.id) else {
            // The view dropped the tab. Its hidden leaves stay, as a tab of their own.
            let mut own = tab.clone();
            own.pane_tree = lost.into_iter().reduce(split_beside);
            sent.insert(position.min(sent.len()), own);
            continue;
        };
        // A view that saw no pane of the tab knows nothing of its pin, unless it says that it took it off.
        sent[index].pinned |= tab.pinned && visible.is_none() && !sent[index].unpinned;
        if sent[index].pane_tree == visible {
            sent[index].pane_tree = Some(tree.clone());
            continue;
        }
        for leaf in lost {
            sent[index].pane_tree = Some(match sent[index].pane_tree.take() {
                Some(first) => split_beside(first, leaf),
                None => leaf,
            });
        }
    }
}

fn split_beside(first: SharedPane, second: SharedPane) -> SharedPane {
    SharedPane::Split {
        direction: SharedPaneDirection::Horizontal,
        ratio: 0.5,
        first: Box::new(first),
        second: Box::new(second),
    }
}

fn collect_hidden(tree: &SharedPane, hidden: &dyn Fn(&str) -> bool, found: &mut Vec<SharedPane>) {
    match tree {
        SharedPane::Leaf {
            backend_session_id, ..
        } => {
            if hidden(backend_session_id) {
                found.push(tree.clone());
            }
        }
        SharedPane::Split { first, second, .. } => {
            collect_hidden(first, hidden, found);
            collect_hidden(second, hidden, found);
        }
    }
}

impl DaemonSessionService {
    pub fn close_intents_path(&self) -> std::path::PathBuf {
        self.paired_ssh_aliases_path().with_file_name(FILE_NAME)
    }

    pub async fn close_intents(&self) -> Vec<CloseIntent> {
        let path = self.close_intents_path();
        ferryx_foundation::blocking::run_blocking(move || load(&path).map_err(IpcError::internal))
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "Could not read the pending closes");
                Vec::new()
            })
    }

    async fn change_intents(
        &self,
        change: impl FnOnce(&mut Vec<CloseIntent>) + Send + 'static,
    ) -> Result<(), String> {
        let path = self.close_intents_path();
        let store = Arc::clone(&self.pane_continuity);
        ferryx_foundation::blocking::run_blocking(move || {
            let mut hides_more = false;
            // The successor of a handover owns the file.
            store
                .while_writes_open(|| {
                    update(&path, |intents| {
                        let before = intents.len();
                        change(intents);
                        hides_more = intents.len() > before;
                    })
                })
                .unwrap_or_else(|| Err("HANDED_OVER".into()))
                .map_err(IpcError::internal)?;
            // No document changed, but they are served without the pane from now on.
            // `show_again` announces the opposite.
            if hides_more {
                store.announce_layouts_read_again();
            }
            Ok(())
        })
        .await
        .map_err(|error| error.to_string())
    }

    /// A user close of a paired proxy. Succeeds once the intent is on disk and the owner has not
    /// refused; an owner that cannot be reached is told later.
    pub(super) async fn close_with_intent(&self, session_id: &str) -> Result<(), String> {
        let known = self.close_intents().await;
        if let Some(intent) = known.iter().find(|intent| intent.names(session_id)) {
            return self.answer_close(intent.clone()).await;
        }
        let Some(descriptor) = self.terminal_service.paired().descriptor(session_id) else {
            // A repeat of a close that the owner has answered in the meantime.
            if self.removed_panes.lock().iter().any(|id| id == session_id) {
                return Ok(());
            }
            return Err("PAIRED_DESCRIPTOR_MISSING".into());
        };
        let workspace_id = self
            .session_metadata
            .read()
            .get(session_id)
            .map(|meta| meta.workspace_id.clone());
        let intent = CloseIntent {
            host_id: descriptor.host_id,
            generation: descriptor.generation,
            session_id: descriptor.target.session_id.clone(),
            target: Some(descriptor.target),
            workspace_id,
            request_id: uuid::Uuid::new_v4().to_string(),
            local_ids: vec![session_id.to_owned()],
        };
        self.defer_close(intent).await
    }

    /// Sends a saved close and answers the user within `CLOSE_ANSWER_BUDGET`. An owner that is
    /// slower is still being told; a refusal that comes later is reported like a resent one.
    async fn answer_close(&self, intent: CloseIntent) -> Result<(), String> {
        let this = self.owned();
        let (answer, answered) = tokio::sync::oneshot::channel();
        ferryx_foundation::task::spawn(async move {
            let sent = this.send_close_intent(&intent).await;
            if let Err(Err(reason)) = answer.send(sent) {
                this.report_refusal(&intent, reason);
            }
        });
        match tokio::time::timeout(CLOSE_ANSWER_BUDGET, answered).await {
            Ok(Ok(sent)) => sent,
            Ok(Err(_)) | Err(_) => Ok(()),
        }
    }

    fn report_refusal(&self, intent: &CloseIntent, reason: String) {
        tracing::warn!(host_id = %intent.host_id, %reason, "The owner refused a close");
        let _ = self
            .remote_event_tx
            .send(super::protocol::DaemonRemoteEvent {
                event: "paired-close-refused".into(),
                payload: serde_json::json!({
                    "hostId": intent.host_id,
                    "sessionId": intent.session_id,
                    "reason": reason,
                }),
            });
    }

    /// Ends the local proxy of a pane whose close is settled. Until then it is only hidden, so a
    /// refusal has nothing to rebuild.
    async fn drop_closed_proxy(&self, session_id: &str) {
        if self
            .terminal_service
            .paired()
            .descriptor(session_id)
            .is_none()
        {
            // A repeat: only this record outlives the daemon that dropped the proxy.
            self.forget_paired_ssh_pane(session_id).await;
            return;
        }
        if let Err(error) = self.terminal_service.close_session(session_id).await {
            tracing::warn!(session_id, %error, "Could not detach a closed paired proxy");
        }
        self.terminal_service.paired().remove_descriptor(session_id);
        self.forget_paired_ssh_pane(session_id).await;
        self.release_session_ownership(session_id);
        self.session_removed(session_id);
        self.agent_states.remove(session_id);
    }

    /// Takes the sessions that are being closed out of a session list.
    pub(crate) async fn hide_closing_sessions(&self, sessions: &mut Vec<String>) {
        // Only a pane of another machine has a pending close. The first output of many panes asks
        // for as many lists at once, and each read of the file would hold a thread.
        let own = |id: &String| self.terminal_service.get_session(id).is_some();
        if sessions.iter().all(own) {
            return;
        }
        let intents = self.close_intents().await;
        sessions.retain(|id| !intents.iter().any(|intent| intent.names(id)));
    }

    /// Saves a close and sends it.
    pub(super) async fn defer_close(&self, intent: CloseIntent) -> Result<(), String> {
        let saved = intent.clone();
        self.change_intents(move |intents| intents.push(saved))
            .await?;
        self.answer_close(intent).await
    }

    /// An error is the owner's refusal, or the daemon failing to reach its own host list.
    async fn send_close_intent(&self, intent: &CloseIntent) -> Result<(), String> {
        // One sender per host: a close that was answered is never sent again.
        let gate = self.close_gate(&intent.host_id);
        let _sending = gate.sending.lock().await;
        // After a handover the successor sends, with the same request id.
        if self.pane_continuity.writes_closed() {
            return Ok(());
        }
        let pending = self.close_intents().await;
        if !pending
            .iter()
            .any(|other| other.request_id == intent.request_id)
        {
            return Ok(());
        }
        let Some(service) = self.paired_hosts.lock().clone() else {
            return Ok(());
        };
        // A close the user is owed must not sit out the pause of a machine that has returned.
        // No more often than the pause's own first step.
        if let Some(target) = &intent.target {
            let mut forced = gate.forced.lock();
            if forced.is_none_or(|at| at.elapsed() >= FORCED_DIAL_GAP) {
                *forced = Some(std::time::Instant::now());
                crate::paired_host::secure_http::forget_offline_pause(&target.machine_id);
            }
        }
        let Ok(hosts) = service.list().await else {
            return Ok(());
        };
        // A removed host can never be told.
        let host = hosts.iter().find(|host| host.host_id == intent.host_id);
        // Set for a close that names an id the owner does not list.
        let mut unlisted_request = None;
        let target = match (&intent.target, host) {
            (Some(target), Some(_)) => Some(target.clone()),
            (None, Some(host)) => match owner_session(&service, intent).await {
                Some(Some(row)) => Some(row.target),
                // Not proof that it closed: the owner may run the pane under a later id, which
                // only its close resolves from this one. The epoch is one every owner has
                // reached, and the request id is new because an earlier send of the intent's
                // may have named another epoch.
                Some(None) => {
                    unlisted_request = Some(uuid::Uuid::new_v4().to_string());
                    Some(RemoteTerminalTarget {
                        machine_id: host.machine_id.clone(),
                        daemon_epoch: Epoch(1),
                        session_id: intent.session_id.clone(),
                    })
                }
                None => return self.close_stays_pending(),
            },
            (_, None) => None,
        };
        let mut request_id = intent.request_id.clone();
        let refused = if let Some(mut target) = target {
            let mut resent = false;
            loop {
                // Bounded: a send that hangs would hold the host's gate against later ones.
                // The next one reuses the request id.
                let sending = crate::ssh::daemon_route::close_session_as(
                    &service,
                    &intent.host_id,
                    intent.generation,
                    &target,
                    true,
                    unlisted_request.as_deref().unwrap_or(&request_id),
                );
                let sent = tokio::select! {
                    sent = sending => sent,
                    () = tokio::time::sleep(SEND_BUDGET) => {
                        *gate.unanswered.lock() = Some("SEND_BUDGET".into());
                        return self.close_stays_pending();
                    }
                    () = gate.expired.notified() => {
                        *gate.unanswered.lock() = Some("SEND_BUDGET".into());
                        return self.close_stays_pending();
                    }
                };
                let Err(error) = sent else {
                    break None;
                };
                // The owner journaled this id without an outcome and will never run it again.
                if error.code == "OPERATION_OUTCOME_UNKNOWN" && !resent {
                    match owner_session(&service, intent).await {
                        Some(Some(row)) => target = row.target,
                        // The owner may run the pane under a later id: see above.
                        Some(None) => {}
                        None => return self.close_stays_pending(),
                    }
                    resent = true;
                    unlisted_request = None;
                    let old = std::mem::replace(&mut request_id, uuid::Uuid::new_v4().to_string());
                    let fresh = request_id.clone();
                    // On disk before it is sent, so that a restart resends the same id.
                    let renamed = self
                        .change_intents(move |intents| {
                            for other in intents.iter_mut().filter(|other| other.request_id == old)
                            {
                                other.request_id = fresh.clone();
                            }
                        })
                        .await;
                    if let Err(error) = renamed {
                        tracing::warn!(%error, "Could not save the new id of a pending close");
                        return self.close_stays_pending();
                    }
                    continue;
                }
                let unanswered = matches!(
                    error.code.as_str(),
                    "HOST_UNAVAILABLE"
                        | "TIMEOUT"
                        | "MACHINE_SERVICE_UNAVAILABLE"
                        | "RATE_LIMITED"
                        | "HANDOVER_BUSY"
                );
                // A second unknown outcome is a failed close, not a lost answer.
                if unanswered || (error.ambiguous && error.code != "OPERATION_OUTCOME_UNKNOWN") {
                    *gate.unanswered.lock() = Some(error.code);
                    return self.close_stays_pending();
                }
                // The owner knows the unlisted id under another epoch and no later id for it.
                if unlisted_request.is_some() && error.code == "STALE_EPOCH" {
                    break None;
                }
                break Some(error.code);
            }
        } else {
            None
        };
        // The intent goes last: a death or a handover before that sends the close again, and
        // every effect of its answer is safe to repeat.
        if refused.is_none() {
            if self.pane_continuity.writes_closed() {
                return Ok(());
            }
            let mut ids = intent.local_ids.clone();
            for id in &intent.local_ids {
                self.drop_closed_proxy(id).await;
            }
            ids.push(intent.session_id.clone());
            if !self.remove_panes_of(ids).await {
                return self.close_stays_pending();
            }
        }
        let done = request_id;
        let removed = self
            .change_intents(move |intents| intents.retain(|other| other.request_id != done))
            .await;
        if let Err(error) = removed {
            tracing::warn!(%error, "Could not drop an answered close");
            return self.close_stays_pending();
        }
        match refused {
            None => Ok(()),
            Some(code) => {
                self.show_again_later(intent.clone());
                Err(code)
            }
        }
    }

    /// The intent is kept; wakes the retry timer.
    fn close_stays_pending(&self) -> Result<(), String> {
        self.close_pending.notify_one();
        Ok(())
    }

    /// Runs `show_again` in its own task. A sender may hold the pane's lock, and showing a pane
    /// reads layouts, which may rebind it. The boxed type ends the recursion of the futures.
    fn show_again_later(&self, intent: CloseIntent) {
        let this = self.owned();
        let shown: futures_util::future::BoxFuture<'static, ()> =
            Box::pin(async move { this.show_again(&intent).await });
        ferryx_foundation::task::spawn(shown);
    }

    /// Raises the revision of every document that shows a refused pane, so that parked polls
    /// wake and views apply it although nothing stored changed.
    async fn show_again(&self, intent: &CloseIntent) {
        let announced = self.raise_stored_layouts(intent).await;
        self.layout_generation
            .send_modify(|generation| *generation = generation.wrapping_add(1));
        self.raise_owner_layouts(intent).await;
        // Last, so that a view reads the raised revisions.
        if !announced {
            self.pane_continuity.announce_layouts_read_again();
        }
    }

    /// Whether a stored document showed the pane; the store has then announced it.
    async fn raise_stored_layouts(&self, intent: &CloseIntent) -> bool {
        let store = Arc::clone(&self.pane_continuity);
        let wanted = intent.clone();
        let raised = ferryx_foundation::blocking::run_blocking(move || {
            store
                .update_layouts_blocking(|file| {
                    let mut any = false;
                    for layout in &mut file.layouts {
                        let shown = layout.tabs.iter().any(|tab| {
                            tab.pane_tree
                                .as_ref()
                                .is_some_and(|tree| shows(tree, &wanted))
                        });
                        if shown {
                            layout.revision = layout.revision.saturating_add(1);
                            any = true;
                        }
                    }
                    Ok::<_, std::convert::Infallible>(any)
                })
                .map_err(|error| IpcError::internal(error.to_string()))
        })
        .await;
        match raised {
            Ok(Ok(any)) => any,
            Err(error) => {
                tracing::warn!(%error, "Could not show a refused pane again");
                false
            }
        }
    }

    /// A target owns the documents of its project: saving one unchanged raises its revision.
    async fn raise_owner_layouts(&self, intent: &CloseIntent) {
        let Some(workspace) = intent.workspace_id.as_deref() else {
            return;
        };
        if !crate::ssh::projects::is_remote(workspace) {
            self.show_again_on_owner(intent).await;
            return;
        }
        let mut keys: Vec<Option<String>> = self
            .pane_continuity
            .layouts()
            .layouts
            .iter()
            .filter(|layout| layout.workspace_id == workspace)
            .map(|layout| layout.worktree_key.clone())
            .collect();
        if !keys.contains(&None) {
            keys.push(None);
        }
        for key in keys {
            let Some(layout) = self.read_layout(workspace, key.as_deref()).await else {
                continue;
            };
            let shown = layout.tabs.iter().any(|tab| {
                tab.pane_tree
                    .as_ref()
                    .is_some_and(|tree| shows(tree, intent))
            });
            if shown {
                // Boxed: saving a layout may itself send closes.
                let saved = Box::pin(self.write_layout(
                    workspace,
                    key.as_deref(),
                    LayoutBase::from(&layout),
                    layout.tabs,
                ))
                .await;
                if saved.is_err() {
                    tracing::warn!(workspace, "Could not raise a target layout revision");
                }
            }
        }
    }

    /// A paired workspace's documents are the owner's: saving one unchanged raises the revision
    /// its parked polls wait on.
    async fn show_again_on_owner(&self, intent: &CloseIntent) {
        let Some(service) = self.paired_hosts.lock().clone() else {
            return;
        };
        let Some(Some(row)) = owner_session(&service, intent).await else {
            return;
        };
        let run = |operation| {
            let request = OperationRequest {
                host_id: intent.host_id.clone(),
                generation: intent.generation,
                operation,
            };
            let service = service.clone();
            async move {
                let answer = MachineClient::new().execute(&service, request).await;
                answer.map(|answer| answer.result)
            }
        };
        let mut keys = vec![None, Some("main".to_owned())];
        let listed = run(Operation::Worktrees {
            workspace_id: row.workspace_id.clone(),
        })
        .await;
        if let Ok(OperationResult::Worktrees(listed)) = listed {
            keys.extend(
                listed
                    .worktrees
                    .into_iter()
                    .filter(|worktree| !worktree.root)
                    .map(|worktree| Some(worktree_layout_key(&worktree.path, &row.workspace_id))),
            );
        }
        for worktree_key in keys {
            let read = run(Operation::LayoutGet {
                workspace_id: row.workspace_id.clone(),
                worktree_key: worktree_key.clone(),
                worktree_folder: None,
                after_revision: None,
            })
            .await;
            let Ok(OperationResult::Layout(layout)) = read else {
                continue;
            };
            let shown = layout.tabs.iter().any(|tab| {
                tab.pane_tree
                    .as_ref()
                    .is_some_and(|tree| shows(tree, intent))
            });
            if !shown {
                continue;
            }
            let saved = run(Operation::LayoutPut {
                workspace_id: row.workspace_id.clone(),
                worktree_key,
                worktree_folder: None,
                base_revision: layout.revision,
                base_start_id: layout.start_id,
                tabs: layout.tabs,
            })
            .await;
            if let Err(error) = saved {
                tracing::warn!(code = %error.code, "Could not raise an owner layout revision");
            }
        }
    }

    /// Sends every pending close; a refused one is reported to the desktop with its reason.
    pub async fn flush_close_intents(&self) {
        let hosts: BTreeSet<String> = self
            .close_intents()
            .await
            .into_iter()
            .map(|intent| intent.host_id)
            .collect();
        futures_util::future::join_all(hosts.iter().map(|host| self.flush_host(host))).await;
    }

    fn close_gate(&self, host_id: &str) -> Arc<CloseGate> {
        Arc::clone(
            self.close_gates
                .lock()
                .entry(host_id.to_owned())
                .or_default(),
        )
    }

    async fn flush_host(&self, host_id: &str) {
        let gate = self.close_gate(host_id);
        // One flush may wait behind the running one: it reads the intents when it starts.
        if gate.flush_waiting.swap(true, Ordering::SeqCst) {
            return;
        }
        let _flushing = gate.flushing.lock().await;
        gate.flush_waiting.store(false, Ordering::SeqCst);
        for intent in self.close_intents().await {
            if intent.host_id != host_id {
                continue;
            }
            if let Err(reason) = self.send_close_intent(&intent).await {
                self.report_refusal(&intent, reason);
            }
        }
    }

    /// Retries whenever a host answers and whenever the paired hosts change.
    pub(super) fn spawn_close_intent_sender(
        self: &Arc<Self>,
        mut contacts: tokio::sync::watch::Receiver<u64>,
    ) {
        let owner = Arc::downgrade(self);
        let hosts = self.paired_hosts.lock().clone();
        let Some(mut hosts) = hosts.map(|service| service.subscribe_authority()) else {
            return;
        };
        ferryx_foundation::task::spawn(async move {
            let mut delay = RETRY_MIN;
            loop {
                let Some(service) = owner.upgrade() else {
                    return;
                };
                // Not awaited: a host that does not answer must not delay the next signal.
                let waiting = !service.close_intents().await.is_empty();
                let pending = Arc::clone(&service.close_pending);
                ferryx_foundation::task::spawn(async move { service.flush_close_intents().await });
                if !next_attempt(&mut delay, waiting, &mut contacts, &mut hosts, &pending).await {
                    return;
                }
            }
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn spawn_close_intent_sender_for_test(
        self: &Arc<Self>,
        contacts: tokio::sync::watch::Receiver<u64>,
    ) {
        self.spawn_close_intent_sender(contacts);
    }

    /// Sends of `host_id` that are running or waiting for their turn.
    #[cfg(any(test, feature = "test-support"))]
    pub fn close_senders_for_test(&self, host_id: &str) -> usize {
        Arc::strong_count(&self.close_gate(host_id)).saturating_sub(2)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn unanswered_close_for_test(&self, host_id: &str) -> Option<String> {
        self.close_gate(host_id).unanswered.lock().clone()
    }

    /// Returns once the send of `host_id` that is running now has finished. Sends nothing.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn close_send_finished_for_test(&self, host_id: &str) {
        drop(self.close_gate(host_id).sending.lock().await);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn expire_close_send_for_test(&self, host_id: &str) {
        self.close_gate(host_id).expired.notify_one();
    }

    /// A desktop's operation on a paired host, with the same rules for its layout documents.
    pub(crate) async fn paired_operation(
        &self,
        hosts: &crate::paired_host::service::PairedHostService,
        request: OperationRequest,
    ) -> Result<OperationResponse, ClientError> {
        let mut request = request;
        let intents = self.close_intents().await;
        let waiting: Vec<CloseIntent> = intents
            .into_iter()
            .filter(|intent| intent.host_id == request.host_id)
            .collect();
        if let Operation::LayoutPut {
            workspace_id,
            worktree_key,
            worktree_folder,
            tabs,
            ..
        } = &mut request.operation
        {
            if !waiting.is_empty() {
                let current = MachineClient::new()
                    .execute(
                        hosts,
                        OperationRequest {
                            host_id: request.host_id.clone(),
                            generation: request.generation,
                            operation: Operation::LayoutGet {
                                workspace_id: workspace_id.clone(),
                                worktree_key: worktree_key.clone(),
                                worktree_folder: worktree_folder.clone(),
                                after_revision: None,
                            },
                        },
                    )
                    .await?;
                if let OperationResult::Layout(current) = current.result {
                    restore_hidden(tabs, &current.tabs, &waiting);
                }
            }
        }
        let mut response = MachineClient::new().execute(hosts, request).await?;
        if let OperationResult::Layout(layout) | OperationResult::LayoutConflict(layout) =
            &mut response.result
        {
            self.hide_closing(&mut layout.tabs).await;
        }
        Ok(response)
    }

    /// Leaves of sessions being closed are not served, nor leaves of the supervisor's panes.
    /// Stored documents stay as they are.
    pub async fn hide_closing(&self, tabs: &mut Vec<SharedTab>) {
        let intents = self.close_intents().await;
        if !intents.is_empty() {
            remove_leaves(tabs, &|id| intents.iter().any(|intent| intent.names(id)));
        }
        self.hide_supervisor_work(tabs).await;
    }

    /// The supervisor's panes belong to no layout. A document a build that adopted them wrote
    /// still names one; its leaf is not served, so the next write drops the tab and the pane runs
    /// on. A role pane waiting for the hub's resume after a crash has no metadata yet, so the
    /// hub's own role pane records tell it then.
    async fn hide_supervisor_work(&self, tabs: &mut Vec<SharedTab>) {
        // Only a leaf without a process here can be a role pane waiting for its resume, so the
        // records are read only then.
        let without_process = std::cell::Cell::new(false);
        remove_leaves(tabs, &|id| {
            if !self.shown_to_people(id) {
                return true;
            }
            if self.terminal_service.get_session(id).is_none() {
                without_process.set(true);
            }
            false
        });
        if !without_process.get() {
            return;
        }
        let panes = self.role_panes();
        let resumed = ferryx_foundation::blocking::run_blocking(move || Ok(panes.session_ids()))
            .await
            .unwrap_or_default();
        if !resumed.is_empty() {
            remove_leaves(tabs, &|id| resumed.contains(id));
        }
    }
}
