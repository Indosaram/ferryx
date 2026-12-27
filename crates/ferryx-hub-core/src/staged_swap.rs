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
    sync_dir_of(live)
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
