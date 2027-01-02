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
/// batch.
pub const CWD_REFRESH_DELAY: Duration = Duration::from_millis(250);

/// Minimum interval between consecutive title-only refreshes. A single title change publishes
/// immediately on the leading edge; continuous spinner animations coalesce onto a trailing 250 ms
/// cadence so high-frequency OSC title frames never saturate the daemon journal.
pub const TITLE_COALESCE_WINDOW: Duration = Duration::from_millis(250);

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
        #[cfg(windows)]
        let cwd = self
            .terminals
            .output_hub()
            .session_pwd(&target.session_id)
            .or_else(|| ferryx_foundation::util::process_cwd(pid))
            .ok_or("CWD_UNAVAILABLE")?;
        #[cfg(not(windows))]
        let cwd = ferryx_foundation::util::process_cwd(pid)
            .or_else(|| self.terminals.output_hub().session_pwd(&target.session_id))
            .ok_or("CWD_UNAVAILABLE")?;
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
        // Check workspace membership under a brief catalog lock instead of holding the global
        // `mutation_gate`: title/cwd refreshes run in SQLite WAL `synchronous=NORMAL` and must
        // never serialize against `createSession` or project registrations.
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

/// Refreshes once now, then once per wake-up: immediately on the leading edge of a title change
/// (coalescing continuous bursts onto [`TITLE_COALESCE_WINDOW`]), otherwise at
/// [`CWD_REFRESH_DELAY`] after the first wake, folding in every wake before it. A pending refresh
/// still runs when the stream closes or the session's mirror goes away, then the loop ends.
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
    let mut last_title_refresh: Option<tokio::time::Instant> = None;
    loop {
        let had_title = title.is_some();
        if let Err(error) = refresh(title.take()).await {
            tracing::debug!(%error, "Machine metadata owner no longer available");
            break;
        }
        if had_title {
            last_title_refresh = Some(tokio::time::Instant::now());
        }
        if !open {
            break;
        }
        // A lagged receiver missed only wake-ups: the mirror saw every byte.
        match receiver.recv().await {
            Ok(_) | Err(RecvError::Lagged(_)) => {}
            Err(RecvError::Closed) => break,
        }
        let mut deadline = tokio::time::Instant::now() + CWD_REFRESH_DELAY;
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
                let now = tokio::time::Instant::now();
                let next_allowed = last_title_refresh.map(|last| last + TITLE_COALESCE_WINDOW);
                match next_allowed {
                    None => break,
                    Some(at) if now >= at => break,
                    Some(at) => {
                        deadline = deadline.min(at);
                    }
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[tokio::test]
    async fn rapid_title_burst_publishes_leading_edge_and_coalesces_spinner_frames() {
        let (tx, rx) = broadcast::channel(64);
        let rev = Arc::new(AtomicU64::new(0));
        let title_text = Arc::new(parking_lot::Mutex::new(String::new()));
        let observed = Arc::new(parking_lot::Mutex::new(Vec::<Option<String>>::new()));

        let read_rev = Arc::clone(&rev);
        let read_text = Arc::clone(&title_text);
        let obs = Arc::clone(&observed);
        let driver = tokio::spawn(refresh_on_wakes(
            rx,
            move || Some((read_rev.load(Ordering::SeqCst), read_text.lock().clone())),
            0,
            None,
            move |t| {
                let obs = Arc::clone(&obs);
                async move {
                    obs.lock().push(t);
                    Ok(())
                }
            },
        ));

        // Let the initial empty refresh complete.
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Fire 15 rapid title updates (simulating a spinner).
        for i in 1..=15u64 {
            *title_text.lock() = format!("frame-{i}");
            rev.store(i, Ordering::SeqCst);
            let _ = tx.send(OutputChunk {
                sequence: i,
                bytes: bytes::Bytes::from_static(b"x"),
                metrics_read_unix_micros: None,
                replay_gap: None,
            });
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Wait for one trailing coalesce window to flush, then close channel.
        tokio::time::sleep(TITLE_COALESCE_WINDOW + Duration::from_millis(80)).await;
        drop(tx);
        driver.await.unwrap();

        let titles: Vec<String> = observed.lock().iter().filter_map(|t| t.clone()).collect();
        assert!(
            !titles.is_empty() && titles.len() <= 3,
            "15 rapid spinner title changes should coalesce to <= 3 refreshes, got: {titles:?}"
        );
        assert_eq!(
            titles.first().map(String::as_str),
            Some("frame-1"),
            "leading edge title publishes immediately"
        );
        assert_eq!(
            titles.last().map(String::as_str),
            Some("frame-15"),
            "trailing edge preserves final title"
        );
    }
}
