//! Durable ownership of panes this daemon opened on an SSH target's own daemon.
//!
//! A pane's in-memory record (`session_metadata`) does not survive a daemon restart, but the
//! target PTY and the paired descriptor do. This file maps each such pane to its `ssh:` project
//! so Remove Project and pane close can still find and stop the target PTY after a restart. An
//! entry is dropped only once the target confirmed the PTY is gone.

use std::collections::BTreeMap;
use std::path::Path;

/// Pane id -> `ssh:` workspace id. A missing file is an empty map; an unreadable or malformed
/// one is an error, so a later write never replaces records it could not read.
pub(crate) fn load(path: &Path) -> Result<BTreeMap<String, String>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|error| format!("PAIRED_SSH_PANES_PARSE: {}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(format!(
            "PAIRED_SSH_PANES_READ: {}: {error}",
            path.display()
        )),
    }
}

pub(crate) fn insert(path: &Path, session_id: &str, workspace_id: &str) -> Result<(), String> {
    update(path, |panes| {
        panes.insert(session_id.to_owned(), workspace_id.to_owned());
    })
}

pub(crate) fn remove(path: &Path, session_id: &str) -> Result<(), String> {
    update(path, |panes| {
        panes.remove(session_id);
    })
}

fn update(path: &Path, change: impl FnOnce(&mut BTreeMap<String, String>)) -> Result<(), String> {
    // A draining predecessor and its successor share this file, so the lock spans processes.
    let _lock =
        super::session_service::RemoteSnapshotFileLock::acquire(&path.with_extension("lock"))
            .map_err(|error| format!("PAIRED_SSH_PANES_LOCK: {error}"))?;
    let mut panes = load(path)?;
    let before = panes.clone();
    change(&mut panes);
    if panes == before {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("PAIRED_SSH_PANES_DIR: {}: {error}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(&panes).map_err(|error| error.to_string())?;
    let temp = path.with_extension(format!("tmp.{}", std::process::id()));
    write_synced(&temp, &bytes)
        .and_then(|()| std::fs::rename(&temp, path))
        .map_err(|error| {
            let _ = std::fs::remove_file(&temp);
            format!("PAIRED_SSH_PANES_WRITE: {}: {error}", path.display())
        })?;
    // The rename is durable only once the directory entry is; Windows has no directory flush.
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        std::fs::File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|error| format!("PAIRED_SSH_PANES_DIR_SYNC: {}: {error}", parent.display()))?;
    }
    Ok(())
}

/// Writes and flushes through one handle opened for writing: `sync_all` is `FlushFileBuffers` on
/// Windows, which refuses a read-only handle.
fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_survive_a_reload_and_leave_only_when_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paired_ssh_panes.json");
        assert!(load(&path).unwrap().is_empty());
        insert(&path, "daemon-session:a", "ssh:one").unwrap();
        insert(&path, "daemon-session:b", "ssh:two").unwrap();
        remove(&path, "daemon-session:a").unwrap();
        let panes = load(&path).unwrap();
        assert_eq!(panes.len(), 1);
        assert_eq!(panes["daemon-session:b"], "ssh:two");
    }

    #[test]
    fn a_malformed_file_is_an_error_and_is_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paired_ssh_panes.json");
        std::fs::write(&path, b"{not json").unwrap();
        assert!(load(&path).is_err());
        assert!(insert(&path, "daemon-session:a", "ssh:one").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
    }
}
