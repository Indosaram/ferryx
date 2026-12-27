//! Owner-lifetime metadata consumption; never depends on a desktop attachment.
use crate::daemon::{session_service::SessionMetaTable, workspace_service::DaemonWorkspaceService};
use crate::terminal::output_hub::OutputChunk;
use crate::{remote::machine_protocol::RemoteTerminalTarget, terminal::TerminalService};
use parking_lot::RwLock;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::{self, error::RecvError, error::TryRecvError};

/// How long a wake that can only have moved the cwd waits before its refresh. Every wake inside
/// the window joins it, so a burst of output costs one refresh per window rather than one per
/// batch; a title change does not wait.
pub const CWD_REFRESH_DELAY: Duration = Duration::from_millis(250);

pub struct MetadataOwner {
    pub workspaces: Arc<DaemonWorkspaceService>,
    pub terminals: Arc<TerminalService>,
    pub metadata: Arc<RwLock<SessionMetaTable>>,
}

impl MetadataOwner {
    /// The target comes from the committed spawn, never from the gateway epoch.
    ///
    /// Titles come from the session's daemon screen mirror, which parses every published chunk
    /// once for every reader; output chunks are only the wake-up that refreshes the cwd and checks
    /// the mirror's title-changed signal. The owner parses nothing itself.
    pub fn subscribe(
        self,
        target: RemoteTerminalTarget,
    ) -> Result<tokio::task::JoinHandle<()>, String> {
        let hub = Arc::clone(self.terminals.output_hub());
        // Subscribe before reading the title, so no title command falls between the two.
        let (_history, receiver) = hub.subscribe(&target.session_id).ok_or("SESSION_EXPIRED")?;
        let (seen, initial) = hub
            .screen_title(&target.session_id)
            .ok_or("METADATA_PARSER_UNAVAILABLE")?;
        // A title the mirror already holds is reported once, as the replayed history did.
        let title = (seen != 0).then_some(initial);
        let session_id = target.session_id.clone();
        let owner = Arc::new(self);
        Ok(ferryx_foundation::task::spawn(refresh_on_wakes(
            receiver,
            move || hub.screen_title(&session_id),
            seen,
            title,
            move |title| {
                let owner = Arc::clone(&owner);
                let target = target.clone();
                ferryx_foundation::blocking::run_blocking(move || {
                    owner
                        .refresh(&target, title)
                        .map_err(ferryx_foundation::ipc_error::IpcError::internal)
                })
            },
        )))
    }

    fn refresh(&self, target: &RemoteTerminalTarget, title: Option<String>) -> Result<(), String> {
        let pty = self
            .terminals
            .get_session(&target.session_id)
            .ok_or("SESSION_EXPIRED")?;
        let pid = pty.pid().ok_or("SESSION_EXPIRED")?;
        let cwd = ferryx_foundation::util::process_cwd(pid).ok_or("CWD_UNAVAILABLE")?;
        let cwd_text = cwd.to_str().ok_or("INVALID_PATH")?;
        // Almost every wake changes nothing. Find that out without the workspace gate, which every
        // workspace mutation also takes; the gate is held only to write.
        {
            let metadata = self.metadata.read();
            let session = metadata
                .get(&target.session_id)
                .and_then(|meta| meta.machine_session.as_ref())
                .ok_or("SESSION_NOT_FOUND")?;
            if session.target != *target {
                return Err("STALE_EPOCH".into());
            }
            if session.cwd == cwd_text && (title.is_none() || session.title == title) {
                return Ok(());
            }
        }
        let _workspace_gate = self.workspaces.mutation_gate.lock();
        let previous = {
            let metadata = self.metadata.read();
            let meta = metadata
                .get(&target.session_id)
                .ok_or("SESSION_NOT_FOUND")?;
            let session = meta.machine_session.as_ref().ok_or("SESSION_NOT_FOUND")?;
            if session.target != *target {
                return Err("STALE_EPOCH".into());
            }
            session.clone()
        };
        let mut updated = previous.clone();
        if !self
            .workspaces
            .catalog
            .lock()
            .as_ref()
            .map_err(Clone::clone)?
            .workspaces
            .contains_key(&updated.workspace_id)
        {
            return Err("SESSION_OWNERSHIP_CHANGED".into());
        }
        updated.cwd = cwd_text.to_owned();
        if let Some(title) = title {
            updated.title = Some(title);
        }
        if updated == previous {
            return Ok(());
        }
        let Some((committed, revision)) =
            self.workspaces.journal.update_session_metadata(&updated)?
        else {
            return Ok(());
        };

        let mut metadata = self.metadata.write();
        let meta = metadata
            .get_mut(&target.session_id)
            .ok_or("SESSION_NOT_FOUND")?;
        let session = meta.machine_session.as_mut().ok_or("SESSION_NOT_FOUND")?;
        if session.target != *target {
            return Err("STALE_EPOCH".into());
        }
        if meta.workspace_id != committed.workspace_id
            || meta.worktree.as_ref().map(|w| (&w.ws_id, &w.slug))
                != committed.worktree.as_ref().map(|w| (&w.ws_id, &w.slug))
        {
            return Err("SESSION_OWNERSHIP_CHANGED".into());
        }
        meta.cwd = cwd;
        *session = committed.clone();
        self.workspaces.machine_events.publish_revision(
            revision.0,
            "sessionMetadataChanged",
            Some(&committed.workspace_id),
            Some(&target.session_id),
            serde_json::json!(committed),
        );
        Ok(())
    }
}

/// Refreshes once now, then once per wake-up: at once when the mirror's title changed, otherwise
/// at [`CWD_REFRESH_DELAY`] after the first wake, folding in every wake before it. A pending
/// refresh still runs when the stream closes or the session's mirror goes away, then the loop
/// ends.
pub async fn refresh_on_wakes<R>(
    mut receiver: broadcast::Receiver<OutputChunk>,
    read_title: impl Fn() -> Option<(u64, String)>,
    mut seen: u64,
    mut title: Option<String>,
    mut refresh: impl FnMut(Option<String>) -> R,
) where
    R: Future<Output = Result<(), ferryx_foundation::ipc_error::IpcError>>,
{
    let mut open = true;
    loop {
        if let Err(error) = refresh(title.take()).await {
            tracing::debug!(%error, "Machine metadata owner no longer available");
            break;
        }
        if !open {
            break;
        }
        // A lagged receiver missed only wake-ups: the mirror saw every byte.
        match receiver.recv().await {
            Ok(_) | Err(RecvError::Lagged(_)) => {}
            Err(RecvError::Closed) => break,
        }
        let deadline = tokio::time::Instant::now() + CWD_REFRESH_DELAY;
        loop {
            // Every queued chunk is the same wake-up.
            while let Ok(_) | Err(TryRecvError::Lagged(_)) = receiver.try_recv() {}
            let Some((revision, current)) = read_title() else {
                open = false;
                break;
            };
            if revision != seen {
                seen = revision;
                title = Some(current);
                break;
            }
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => break,
                received = receiver.recv() => {
                    if let Err(RecvError::Closed) = received {
                        open = false;
                        break;
                    }
                }
            }
        }
    }
}
