//! Owner-lifetime metadata consumption; never depends on a desktop attachment.
use crate::daemon::{
    session_service::SessionMetaTable, workspace_service::DaemonWorkspaceService,
};
use crate::{remote::machine_protocol::RemoteTerminalTarget, terminal::TerminalService};
use parking_lot::RwLock;
use std::sync::Arc;

pub(super) struct MetadataOwner {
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
    pub(super) fn subscribe(
        self,
        target: RemoteTerminalTarget,
    ) -> Result<tokio::task::JoinHandle<()>, String> {
        let hub = self.terminals.output_hub();
        // Subscribe before reading the title, so no title command falls between the two.
        let (_history, mut receiver) = hub
            .subscribe(&target.session_id)
            .ok_or("SESSION_EXPIRED")?;
        let (mut seen, initial) = hub
            .screen_title(&target.session_id)
            .ok_or("METADATA_PARSER_UNAVAILABLE")?;
        // A title the mirror already holds is reported once, as the replayed history did.
        let mut title = (seen != 0).then_some(initial);
        Ok(tokio::spawn(async move {
            loop {
                let owner = Self {
                    workspaces: self.workspaces.clone(),
                    terminals: self.terminals.clone(),
                    metadata: self.metadata.clone(),
                };
                let current_target = target.clone();
                let result = crate::ipc::run_blocking(move || {
                    owner
                        .refresh(&current_target, title)
                        .map_err(crate::ipc::IpcError::internal)
                })
                .await;
                if let Err(error) = result {
                    tracing::debug!(%error, "Machine metadata owner no longer available");
                    break;
                }
                // Every queued chunk is the same wake-up; refresh once for the whole batch. A
                // lagged receiver missed only wake-ups: the mirror saw every byte.
                match receiver.recv().await {
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
                loop {
                    match receiver.try_recv() {
                        Ok(_) | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {}
                        // Closed is reported by the next recv(), after this batch's refresh.
                        Err(
                            tokio::sync::broadcast::error::TryRecvError::Empty
                            | tokio::sync::broadcast::error::TryRecvError::Closed,
                        ) => break,
                    }
                }
                let Some((revision, current)) =
                    self.terminals.output_hub().screen_title(&target.session_id)
                else {
                    break;
                };
                title = (revision != seen).then_some(current);
                seen = revision;
            }
        }))
    }

    fn refresh(&self, target: &RemoteTerminalTarget, title: Option<String>) -> Result<(), String> {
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
        let pty = self
            .terminals
            .get_session(&target.session_id)
            .ok_or("SESSION_EXPIRED")?;
        let pid = pty.pid().ok_or("SESSION_EXPIRED")?;
        let cwd = crate::ipc::terminal::process_cwd(pid).ok_or("CWD_UNAVAILABLE")?;
        updated.cwd = cwd.to_str().ok_or("INVALID_PATH")?.to_owned();
        if let Some(title) = title {
            updated.title = Some(title);
        }
        if updated == previous {
            return Ok(());
        }
        let Some((committed, revision)) = self
            .workspaces
            .journal
            .update_session_metadata(&updated)?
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
