//! Bringing planned panes back once clients are served, and the user's `RetryPaneRestore`. Agent
//! panes are resumed by [`super::resume`]. An interrupted shell reopens as a new shell whose history starts with a notice: nothing is typed
//! into it and no earlier command is run.

use super::listing::PROCESSES_UNLISTED;
use super::records::RestoreSpawn;
use super::recovery::{self, QueuedRestore};
use super::store::{
    PaneContinuity, PaneContinuityStore, PaneKind, PaneRecord, PaneState, PaneStoreError,
};
use crate::daemon::handover::SpawnOwnerGuard;
use crate::daemon::protocol::{PaneContinuityState, PANE_NOT_RESTORABLE};
use crate::daemon::session_service::{DaemonSessionService, SpawnOptions};
use crate::remote::machine_protocol::SharedPane;
use crate::worktree::WorktreeIdentity;
use ferryx_remote_gateway::machine_backend::MachineSpawnFailure;
use futures_util::{stream::FuturesUnordered, FutureExt, StreamExt};
use std::{
    path::Path,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_CONCURRENT_RESTORES: usize = 3;

pub const REASON_CWD_MISSING: &str = "cwdMissing";
pub const REASON_SPAWN_FAILED: &str = "spawnFailed";

const HANDOVER_BUSY: &str = "HANDOVER_BUSY";
const UNAVAILABLE: &str = "MACHINE_SERVICE_UNAVAILABLE";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

fn mark_attempt(record: &mut PaneRecord) {
    record.attempts = record.attempts.saturating_add(1);
    record.last_attempt_at_ms = Some(now_ms());
}

/// The one line a reopened shell's history starts with.
fn notice(record: &PaneRecord, cwd_found: bool) -> String {
    let now = time::OffsetDateTime::now_utc();
    let mut text = format!(
        "\x1b[0m\x1b[33m[Ferryx: the previous program here was interrupted and its command was \
         not run again ({} {:02}:{:02} UTC).",
        now.date(),
        now.hour(),
        now.minute()
    );
    if !cwd_found {
        let root = if record.worktree.is_some() {
            "worktree"
        } else {
            "workspace"
        };
        // A directory name must not smuggle control sequences into the terminal.
        let gone: String = record.cwd.chars().filter(|ch| !ch.is_control()).collect();
        if !gone.is_empty() {
            text.push_str(&format!(" {gone} is gone."));
        }
        text.push_str(&format!(" This shell started in the {root} root."));
    }
    text.push_str("]\x1b[0m\r\n");
    text
}

/// The shell a restored pane opens with, and what to say when the recorded one is gone. Blocking.
pub(super) fn restore_shell(recorded: Option<String>) -> (Option<String>, Option<String>) {
    use crate::terminal::shell::{is_on_path, resolve_shell_command_pure, TargetPlatform};
    let Some(recorded) = recorded else {
        return (None, None);
    };
    let program = resolve_shell_command_pure(
        Some(&recorded),
        TargetPlatform::CURRENT,
        is_on_path,
        |key| std::env::var(key).ok(),
    )
    .program;
    if is_on_path(&program) || (cfg!(windows) && is_on_path(&format!("{program}.exe"))) {
        return (Some(recorded), None);
    }
    let notice = format!(
        "\x1b[0m\x1b[33m[Ferryx: the shell {recorded} is gone; this pane uses the default \
         shell.]\x1b[0m\r\n"
    );
    (None, Some(notice))
}

/// Where a restoring shell opens and what it carries into its new record.
async fn shell_spawn(record: &PaneRecord) -> (SpawnOptions, RestoreSpawn) {
    let (cwd, recorded) = (record.cwd.clone(), record.shell.clone());
    let (cwd_found, (shell, shell_gone)) = ferryx_foundation::task::spawn_blocking(move || {
        (
            !cwd.is_empty() && Path::new(&cwd).is_dir(),
            restore_shell(recorded),
        )
    })
    .await
    .unwrap_or_default();
    let options = SpawnOptions {
        worktree: record.worktree.clone(),
        cwd: cwd_found.then(|| record.cwd.clone()),
        cols: record.cols,
        rows: record.rows,
        shell,
    };
    let restore = RestoreSpawn {
        session_id: record.session_id.clone(),
        recovered_from: record
            .recovered_from
            .clone()
            .unwrap_or_else(|| record.session_id.clone()),
        attempts: record.attempts,
        continuity: PaneContinuity {
            state: PaneContinuityState::Interrupted,
            // A record without any directory never had one to lose.
            reason: (!cwd_found && !record.cwd.is_empty()).then(|| REASON_CWD_MISSING.into()),
        },
        notice: Some(notice(record, cwd_found) + shell_gone.as_deref().unwrap_or_default()),
        preloaded_scrollback: None,
        account_id: None,
    };
    (options, restore)
}

/// A record for a layout leaf that has none, at the root of the worktree its layout names. An
/// external worktree is published only as a digest of its path, so its pane opens at the
/// workspace root.
pub(super) fn unrecorded_pane(store: &PaneContinuityStore, session_id: &str) -> Option<PaneRecord> {
    let layouts = store.layouts();
    let mut found: Option<(&str, Option<&str>)> = None;
    for layout in &layouts.layouts {
        let mut named = false;
        for tree in layout.tabs.iter().filter_map(|tab| tab.pane_tree.as_ref()) {
            recovery::for_each_leaf(&mut tree.clone(), &mut |leaf| {
                named |= matches!(leaf, SharedPane::Leaf { backend_session_id, .. }
                    if backend_session_id.as_str() == session_id);
            });
        }
        let slug = layout
            .worktree_key
            .as_deref()
            .and_then(|key| key.strip_prefix("wt:"));
        // A worktree document is more precise than the workspace-level one.
        if named && (found.is_none() || slug.is_some()) {
            found = Some((layout.workspace_id.as_str(), slug));
        }
    }
    let (workspace_id, slug) = found?;
    let mut record = super::records::SpawnedPane {
        session_id,
        workspace_id,
        worktree: slug.map(|slug| WorktreeIdentity {
            ws_id: workspace_id.to_string(),
            slug: slug.to_string(),
        }),
        cwd: String::new(),
        size: (80, 24),
        client_request_id: session_id,
        account_id: None,
        shell: None,
        startup: None,
        pid: None,
        restore: None,
    }
    .into_record();
    record.state = PaneState::NotRunning;
    Some(record)
}

impl DaemonSessionService {
    /// Restores the queued panes, a few at a time, and then those the plan had to hold back.
    /// Run it once clients are served.
    pub async fn run_pane_restores(self: Arc<Self>) {
        let mut running = FuturesUnordered::new();
        let held_back = self.settle_pending_restores();
        tokio::pin!(held_back);
        let mut settled = false;
        // Lets the continuity harness keep restores queued for as long as this daemon lives.
        let hold = cfg!(feature = "test-support")
            && std::env::var_os("FERRYX_TEST_RESTORE_ONE_THEN_HOLD").is_some();
        let mut allowed = if hold { 1 } else { usize::MAX };
        loop {
            while allowed > 0 && running.len() < MAX_CONCURRENT_RESTORES {
                let Some(queued) = self.recovery.take_next() else {
                    break;
                };
                allowed -= 1;
                let service = Arc::clone(&self);
                running.push(
                    async move {
                        let session_id = queued.restore.session_id.clone();
                        service.restore_queued(queued).await;
                        let current = service.pane_records.current_id(&session_id);
                        service
                            .await_missing_tabs(Some([(current, None)].into()))
                            .await;
                        service.publish_settled_pane(&session_id);
                    }
                    .boxed(),
                );
            }
            if settled && self.recovery.awaits_listing() && !self.pane_records.is_stopping() {
                held_back.set(self.settle_pending_restores());
                settled = false;
            }
            if settled && running.is_empty() {
                return;
            }
            tokio::select! {
                Some(()) = running.next() => {}
                () = self.recovery.queued.notified() => {}
                () = &mut held_back, if !settled => settled = true,
            }
        }
    }

    async fn restore_queued(&self, mut queued: QueuedRestore) {
        // Held over the attempt count and the spawn, so no handover can refuse a counted attempt.
        let Some(_gate) = self.spawn_owner_when_open().await else {
            return;
        };
        if self.pane_records.is_stopping() {
            return;
        }
        let session_id = queued.restore.session_id.clone();
        let id = session_id.clone();
        let counted = self
            .pane_records
            .apply(move |file| {
                let record = file.records.get_mut(&id)?;
                // A close that arrived while the pane was queued wins.
                (record.state == PaneState::Restoring).then(|| {
                    mark_attempt(record);
                    record.clone()
                })
            })
            .await;
        let record = match counted {
            Ok(Some(record)) => record,
            Ok(None) | Err(PaneStoreError::HandedOver) => return,
            Err(error) => {
                tracing::warn!(%error, %session_id, "Could not count a pane restore");
                self.fail_restore(session_id).await;
                return;
            }
        };
        if record.kind == PaneKind::Agent {
            // Any other failure is kept in the pane's record.
            let resumed = self.resume_pane(record, queued.claim.take()).await;
            if resumed.is_err_and(|code| code == PROCESSES_UNLISTED) {
                let planned = queued.record.clone();
                self.pane_records
                    .record(move |file| {
                        if let Some(record) = file.records.get_mut(&planned.session_id) {
                            if record.state == PaneState::Restoring {
                                // Nothing was started, so it was no attempt.
                                record.attempts = planned.attempts;
                                record.last_attempt_at_ms = planned.last_attempt_at_ms;
                            }
                        }
                    })
                    .await;
                self.recovery.await_listing(queued);
            }
            return;
        }
        let (options, restore) = shell_spawn(&record).await;
        queued.restore = restore;
        if let Err(error) = Box::pin(self.spawn_queued_restore(queued, options)).await {
            tracing::warn!(%error, %session_id, "Could not reopen an interrupted shell");
            self.fail_restore(session_id).await;
        }
    }

    /// Waits while a handover holds this daemon back, until it is aborted. `None` when the
    /// daemon is going away.
    pub(super) async fn spawn_owner_when_open(&self) -> Option<SpawnOwnerGuard> {
        let manager = self.handover_manager.upgrade()?;
        let mut reopened = manager.subscribe_spawn_gate();
        loop {
            match manager.retain_spawn_owner() {
                Ok(gate) => return Some(gate),
                Err(_) => reopened.changed().await.ok()?,
            }
        }
    }

    /// Makes the layouts name the current ids and wakes their readers.
    pub(super) async fn republish_layouts(&self) {
        let store = Arc::clone(&self.pane_continuity);
        match ferryx_foundation::task::spawn_blocking(move || recovery::rewrite_layouts(&store))
            .await
        {
            Ok(Ok(())) => self
                .layout_generation
                .send_modify(|value| *value = value.wrapping_add(1)),
            // The records hold the mapping; the next start applies it.
            Ok(Err(error)) => tracing::warn!(%error, "Could not rename a restored pane"),
            Err(error) => tracing::warn!(%error, "Renaming a restored pane failed"),
        }
    }

    /// Keeps the pane in its layout, waiting for the user's retry.
    async fn fail_restore(&self, session_id: String) {
        self.pane_records
            .record(move |file| {
                if let Some(record) = file.records.get_mut(&session_id) {
                    if record.state == PaneState::Restoring {
                        recovery::park(record, PaneContinuityState::Failed, REASON_SPAWN_FAILED);
                        record.updated_at_ms = now_ms();
                    }
                }
            })
            .await;
    }

    /// `RetryPaneRestore`: reopens a failed or interrupted pane that has no process. Succeeds
    /// without doing anything while the pane runs or is being restored. The refusal is a wire
    /// code, with the living agent's pid and command when that is what blocks the retry.
    pub async fn retry_pane_restore(&self, session_id: &str) -> Result<(), MachineSpawnFailure> {
        let Some(service) = self.this.upgrade() else {
            return Err(UNAVAILABLE.into());
        };
        let session_id = session_id.to_string();
        if let Some(forwarded) = Box::pin(service.retry_pending_pane(&session_id)).await {
            return forwarded.map_err(Into::into);
        }
        // A restore that has started is not cancelled with its caller.
        ferryx_foundation::task::spawn(async move {
            let result = service.retry_restore(&session_id).await;
            if result.is_ok() {
                let current = service.pane_records.current_id(&session_id);
                service
                    .await_missing_tabs(Some([(current, None)].into()))
                    .await;
            }
            service.publish_settled_pane(&session_id);
            result
        })
        .await
        .map_err(|_| "OPERATION_OUTCOME_UNKNOWN".to_string())?
    }

    async fn workspace_is_gone(&self, record: PaneRecord) -> Result<bool, String> {
        let workspaces = Arc::clone(&self.workspace_service);
        ferryx_foundation::task::spawn_blocking(move || {
            matches!(
                Self::pane_workspace(&workspaces, &record),
                recovery::Workspace::Missing(_)
            )
        })
        .await
        .map_err(|_| UNAVAILABLE.to_string())
    }

    async fn retry_restore(&self, session_id: &str) -> Result<(), MachineSpawnFailure> {
        if self.recovery_unopened() {
            return Err(UNAVAILABLE.into());
        }
        let pane = self.pane_records.current_id(session_id);
        let one = Arc::clone(self.recovery.retries.lock().entry(pane).or_default());
        let _one = one.lock().await;
        let id = self.pane_records.current_id(session_id);
        let existing = self.pane_records.get(&id);
        let survivor = match existing.clone() {
            Some(record) if record.kind == PaneKind::Agent => {
                let listing = self.recovery.listing();
                ferryx_foundation::task::spawn_blocking(move || {
                    recovery::living_agent(&record, &listing)
                })
                .await
                .map_err(|error| error.to_string())?
                .map_err(|_| UNAVAILABLE.to_string())?
                .map(|(process, command)| {
                    (
                        process.pid,
                        command.unwrap_or_else(|| "unknown command".into()),
                    )
                })
            }
            _ => None,
        };
        let unrecorded = match existing {
            Some(record) => match record.state {
                PaneState::Running | PaneState::Restoring => return Ok(()),
                // An agent whose process survived must not get a second one.
                PaneState::NotRunning
                    if record.kind == PaneKind::Shell
                        || (recovery::resumable(&record) && survivor.is_none()) =>
                {
                    // Refused with the record unchanged, so a later start can still restore it.
                    if self.workspace_is_gone(record).await? {
                        return Err(PANE_NOT_RESTORABLE.into());
                    }
                    None
                }
                PaneState::NotRunning => {
                    return Err(MachineSpawnFailure {
                        survivor,
                        ..PANE_NOT_RESTORABLE.into()
                    })
                }
                _ => return Err(PANE_NOT_RESTORABLE.into()),
            },
            None if self.recovery.orphan_continuity(&id).is_some() => Some(
                unrecorded_pane(&self.pane_continuity, &id)
                    .ok_or_else(|| PANE_NOT_RESTORABLE.to_string())?,
            ),
            None => return Err(PANE_NOT_RESTORABLE.into()),
        };
        let manager = self
            .handover_manager
            .upgrade()
            .ok_or_else(|| UNAVAILABLE.to_string())?;
        let _gate = manager
            .retain_spawn_owner()
            .map_err(|_| HANDOVER_BUSY.to_string())?;
        if self.pane_records.is_stopping() {
            return Err(UNAVAILABLE.into());
        }
        let old_id = id.clone();
        let record = self
            .pane_records
            .apply(move |file| {
                if let Some(record) = unrecorded {
                    file.records.entry(old_id.clone()).or_insert(record);
                }
                let record = file.records.get_mut(&old_id)?;
                if record.state != PaneState::NotRunning {
                    return None;
                }
                record.attempts = 0;
                // Only an id that no process was ever started for is used again.
                let reuse_id = record.recovered_from.is_some()
                    && record.processes.is_empty()
                    && record.last_attempt_at_ms.is_none();
                let next = recovery::file_restore(file, &old_id, reuse_id, now_ms())?;
                let record = file.records.get_mut(&next)?;
                mark_attempt(record);
                Some(record.clone())
            })
            .await
            .map_err(|error| {
                tracing::warn!(%error, "Could not record a pane retry");
                UNAVAILABLE.to_string()
            })?
            .ok_or_else(|| PANE_NOT_RESTORABLE.to_string())?;
        self.recovery.forget_orphan(&id);
        self.republish_layouts().await;
        if record.kind == PaneKind::Agent {
            let session_id = record.session_id.clone();
            let resumed = Box::pin(self.resume_pane(record, None)).await;
            if resumed
                .as_ref()
                .is_err_and(|code| code == PROCESSES_UNLISTED)
            {
                // Left to another Retry, as before this one.
                self.fail_restore(session_id).await;
                return Err(UNAVAILABLE.into());
            }
            return Ok(resumed?);
        }
        let (options, restore) = shell_spawn(&record).await;
        match Box::pin(self.handle_restore_spawn(
            restore,
            &record.client_request_id,
            &record.workspace_id,
            options,
            None,
        ))
        .await
        {
            Ok(_) => Ok(()),
            Err(error) => {
                tracing::warn!(%error, session_id = %record.session_id, "A pane retry failed");
                self.fail_restore(record.session_id).await;
                Err(PANE_NOT_RESTORABLE.into())
            }
        }
    }
}
