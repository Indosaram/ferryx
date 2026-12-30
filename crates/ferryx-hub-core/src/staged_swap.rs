//! The renames that put a merged hub database under the live name, and the end of a swap that was
//! cut off between them. The checkpoint import merges and swaps; every open of the hub database
//! finishes what a crash left ([`crate::storage::connect`]).
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Follows the live name on the merged copy once it is complete, up to its place under the live
/// name. The stamp after it is that of the backup.
pub const MERGED_SUFFIX: &str = ".merged-";
/// Follows the live name, with a stamp, on the database a swap replaced.
pub const BACKUP_SUFFIX: &str = ".pre-move-";
/// How many newest `<live>.pre-move-<stamp>` backup groups (plus `-wal`/`-shm` sidecars) are
/// retained after a successful swap.
pub const PRE_MOVE_BACKUPS_KEPT: usize = 2;

pub fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Finishes a swap that ended after it began to move the files of `live`: the merged database
/// goes to the live name, which nothing has then, and what is left of the old one to its backup. A
/// merged file beside a live database is of a swap that never began and is removed. The caller
/// holds the open lock of `live`. Blocking.
pub fn finish_interrupted_swap(live: &Path) -> io::Result<()> {
    let (Some(dir), Some(name)) = (live.parent(), live.file_name()) else {
        return Ok(());
    };
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    let prefix = format!("{}{MERGED_SUFFIX}", name.to_string_lossy());
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(stamp) = name.to_str().and_then(|name| name.strip_prefix(&prefix)) else {
            continue;
        };
        if live.try_exists()? {
            fs::remove_file(entry.path())?;
        } else {
            swap_in(live, &entry.path(), stamp, &|from: &Path, to: &Path| {
                fs::rename(from, to)
            })?;
        }
    }
    Ok(())
}

/// Moves the old database aside and the sealed `merged` one to the live name. The old one and its
/// `-wal`/`-shm` sidecars are kept as `hub.sqlite.pre-move-<stamp>` (plus the same suffixes); a
/// stale WAL must never meet the new file. A failed swap puts the old files back. `install` moves
/// `merged` onto the live name.
pub fn swap_in(
    live: &Path,
    merged: &Path,
    stamp: &str,
    install: &dyn Fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let backup = suffixed(live, &format!("{BACKUP_SUFFIX}{stamp}"));
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    for suffix in ["", "-wal", "-shm"] {
        let from = suffixed(live, suffix);
        if !from.exists() {
            continue;
        }
        let to = suffixed(&backup, suffix);
        if let Err(error) = fs::rename(&from, &to) {
            undo_moves(&moved);
            return Err(error);
        }
        moved.push((from, to));
    }
    if let Err(error) = install(merged, live) {
        undo_moves(&moved);
        return Err(error);
    }
    sync_dir_of(live)?;
    if let Err(error) = prune_pre_move_backups(live, PRE_MOVE_BACKUPS_KEPT) {
        tracing::warn!(%error, path = %live.display(), "old pre-move backup cleanup failed");
    }
    Ok(())
}

/// Removes all but the newest `keep` `<live>.pre-move-<stamp>` backup groups beside `live`,
/// deleting matching `-wal` and `-shm` sidecars with their base backup. Returns the number of
/// removed files or directories.
pub fn prune_pre_move_backups(live: &Path, keep: usize) -> io::Result<usize> {
    prune_stamped_backups(live, BACKUP_SUFFIX, keep)
}

/// Removes all but the newest `keep` `<live><suffix><stamp>` backup groups (with `-wal`/`-shm`
/// sidecars) beside `live`. Returns the number of removed files or directories.
pub fn prune_stamped_backups(live: &Path, suffix: &str, keep: usize) -> io::Result<usize> {
    let (Some(dir), Some(name)) = (live.parent(), live.file_name()) else {
        return Ok(0);
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let prefix = format!("{}{suffix}", name.to_string_lossy());
    let mut stamps: Vec<String> = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let fname = entry.file_name();
        let Some(rest) = fname.to_str().and_then(|s| s.strip_prefix(&prefix)) else {
            continue;
        };
        let stamp = rest
            .strip_suffix("-wal")
            .or_else(|| rest.strip_suffix("-shm"))
            .unwrap_or(rest);
        if stamp.is_empty() {
            continue;
        }
        stamps.push(stamp.to_owned());
    }
    stamps.sort();
    stamps.dedup();
    // Numeric unix-timestamp stamps sort chronologically by `(len, stamp)`; lexicographic fallback
    // keeps non-numeric stamps deterministic.
    stamps.sort_by(|a, b| {
        let a_num = a.bytes().all(|c| c.is_ascii_digit());
        let b_num = b.bytes().all(|c| c.is_ascii_digit());
        match (a_num, b_num) {
            (true, true) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
            _ => a.cmp(b),
        }
    });
    let mut removed = 0usize;
    for stamp in stamps.iter().rev().skip(keep) {
        for sidecar in ["", "-wal", "-shm"] {
            let candidate = dir.join(format!("{prefix}{stamp}{sidecar}"));
            match fs::symlink_metadata(&candidate) {
                Ok(meta) if meta.is_dir() => {
                    fs::remove_dir_all(&candidate)?;
                    removed += 1;
                }
                Ok(_) => {
                    fs::remove_file(&candidate)?;
                    removed += 1;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(removed)
}

/// Makes the renames beside `path` durable. Windows cannot open a directory plainly; NTFS
/// journals the rename.
pub fn sync_dir_of(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        fs::File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn undo_moves(moved: &[(PathBuf, PathBuf)]) {
    for (from, to) in moved.iter().rev() {
        if let Err(error) = fs::rename(to, from) {
            tracing::warn!(%error, path = %from.display(), "staged swap rollback failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "ferryx-staged-swap-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn swap_in_prunes_old_pre_move_backups_keeping_newest_two() {
        let dir = temp_dir("prune-pre-move");
        let live = dir.join("hub.sqlite");
        fs::write(&live, b"live-4").unwrap();
        fs::write(suffixed(&live, "-wal"), b"wal-4").unwrap();
        for stamp in ["100", "200", "300", "1000"] {
            let base = suffixed(&live, &format!("{BACKUP_SUFFIX}{stamp}"));
            fs::write(&base, stamp.as_bytes()).unwrap();
            fs::write(suffixed(&base, "-wal"), b"wal").unwrap();
            fs::write(suffixed(&base, "-shm"), b"shm").unwrap();
        }
        let merged = suffixed(&live, &format!("{MERGED_SUFFIX}1001"));
        fs::write(&merged, b"new-live").unwrap();
        swap_in(&live, &merged, "1001", &|from, to| fs::rename(from, to)).unwrap();
        assert_eq!(fs::read(&live).unwrap(), b"new-live");
        for kept in ["1000", "1001"] {
            assert!(suffixed(&live, &format!("{BACKUP_SUFFIX}{kept}")).exists());
        }
        for pruned in ["100", "200", "300"] {
            let base = suffixed(&live, &format!("{BACKUP_SUFFIX}{pruned}"));
            assert!(!base.exists(), "expected {pruned} removed");
            assert!(!suffixed(&base, "-wal").exists());
            assert!(!suffixed(&base, "-shm").exists());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_stamped_backups_handles_pre_lease_groups_and_numeric_order() {
        let dir = temp_dir("prune-pre-lease");
        let live = dir.join("hub.sqlite");
        for stamp in ["9", "10", "100", "1000"] {
            let base = suffixed(&live, &format!(".pre-lease-{stamp}"));
            fs::write(&base, stamp.as_bytes()).unwrap();
            fs::write(suffixed(&base, "-wal"), b"w").unwrap();
        }
        let removed = prune_stamped_backups(&live, ".pre-lease-", 2).unwrap();
        assert_eq!(removed, 4);
        assert!(suffixed(&live, ".pre-lease-100").exists());
        assert!(suffixed(&live, ".pre-lease-1000").exists());
        assert!(!suffixed(&live, ".pre-lease-9").exists());
        assert!(!suffixed(&live, ".pre-lease-10").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
