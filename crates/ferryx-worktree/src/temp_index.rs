//! Temporary git index runner for worktree snapshots and checkpoints.
//!
//! Each [`TempIndex`] allocates a unique `GIT_INDEX_FILE` inside the system temp directory and
//! removes it on [`Drop`], so snapshot operations never touch the repository's real `.git/index`
//! and a crash cannot leave a stray index inside a user's worktree.

use std::path::{Path, PathBuf};

/// A git object id: 40 (SHA-1) or 64 (SHA-256) hex characters. Anything else is refused before
/// it can reach a `git` argv.
pub fn is_tree_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// A temporary `GIT_INDEX_FILE` that is deleted when it goes out of scope.
///
/// The path is unique per snapshot and lives in the system temp dir, never in the repository, so
/// a crash cannot leave a stray index inside a user's worktree.
pub struct TempIndex {
    pub path: PathBuf,
}

impl TempIndex {
    pub fn new() -> Result<Self, ferryx_foundation::ipc_error::IpcError> {
        let unique = format!(
            "ferryx-temp-index-{}-{}.index",
            std::process::id(),
            next_sequence()
        );
        let path = std::env::temp_dir().join(unique);
        let _ = std::fs::remove_file(&path);
        Ok(Self { path })
    }

    /// Copies the checkout's real `.git/index` (including its stat cache) into this temporary
    /// index without spawning `git` or taking `.git/index.lock`. Preserves the source mtime so
    /// Git's racy-git check remains accurate. Returns `true` when seeded, `false` when no usable
    /// `.git/index` exists (e.g. an unborn repository).
    pub fn seed_from_git_index(&self, cwd: &Path) -> bool {
        let Some(real_index) = resolve_git_index_path(cwd) else {
            return false;
        };
        let Ok(meta) = std::fs::metadata(&real_index) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        if std::fs::copy(&real_index, &self.path).is_err() {
            let _ = std::fs::remove_file(&self.path);
            return false;
        }
        if let Ok(mtime) = meta.modified() {
            if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&self.path) {
                let _ = file.set_modified(mtime);
            }
        }
        true
    }

    pub fn run(
        &self,
        cwd: &Path,
        args: &[&str],
    ) -> Result<String, ferryx_foundation::ipc_error::IpcError> {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(cwd)
            // Snapshots must round-trip worktree bytes verbatim on every OS; Windows defaults
            // `core.autocrlf=true`, which would otherwise rewrite LF files to CRLF on restore.
            .arg("-c")
            .arg("core.autocrlf=false")
            .args(args)
            .env("GIT_INDEX_FILE", &self.path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|error| {
                ferryx_foundation::ipc_error::IpcError::internal(format!(
                    "git {} could not start: {error}",
                    args.join(" ")
                ))
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(ferryx_foundation::ipc_error::IpcError::internal(format!(
                "git {} exited {}: {}",
                args.join(" "),
                output.status.code().unwrap_or(-1),
                stderr.trim()
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Runs `git` against this temporary index while streaming `stdin_bytes` on a scoped writer
    /// thread so large NUL-delimited path lists cannot deadlock on pipe buffers.
    pub fn run_with_stdin(
        &self,
        cwd: &Path,
        args: &[&str],
        stdin_bytes: &[u8],
    ) -> Result<String, ferryx_foundation::ipc_error::IpcError> {
        let mut child = std::process::Command::new("git")
            .arg("-C")
            .arg(cwd)
            .arg("-c")
            .arg("core.autocrlf=false")
            .args(args)
            .env("GIT_INDEX_FILE", &self.path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|error| {
                ferryx_foundation::ipc_error::IpcError::internal(format!(
                    "git {} could not start: {error}",
                    args.join(" ")
                ))
            })?;
        let mut stdin = child.stdin.take();
        let (write_result, output_result) = std::thread::scope(|scope| {
            let writer = scope.spawn(move || {
                if let Some(mut pipe) = stdin.take() {
                    use std::io::Write as _;
                    pipe.write_all(stdin_bytes)
                } else {
                    Ok(())
                }
            });
            let output_result = child.wait_with_output();
            let write_result = writer
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("stdin writer thread panicked")));
            (write_result, output_result)
        });
        let output = output_result.map_err(|error| {
            ferryx_foundation::ipc_error::IpcError::internal(format!(
                "git {} failed to wait: {error}",
                args.join(" ")
            ))
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(ferryx_foundation::ipc_error::IpcError::internal(format!(
                "git {} exited {}: {}",
                args.join(" "),
                output.status.code().unwrap_or(-1),
                stderr.trim()
            )));
        }
        if let Err(error) = write_result {
            if error.kind() != std::io::ErrorKind::BrokenPipe {
                return Err(ferryx_foundation::ipc_error::IpcError::internal(format!(
                    "git {} stdin write failed: {error}",
                    args.join(" ")
                )));
            }
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

/// Resolves `<git-dir>/index` for a checkout root without spawning `git`, handling both primary
/// `.git/` directories and linked worktree `.git` pointer files (`gitdir: ...`).
fn resolve_git_index_path(cwd: &Path) -> Option<PathBuf> {
    let dot_git = cwd.join(".git");
    let meta = std::fs::metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return Some(dot_git.join("index"));
    }
    if meta.is_file() {
        let raw = std::fs::read_to_string(&dot_git).ok()?;
        let first_line = raw.lines().next()?.trim();
        let gitdir_raw = first_line.strip_prefix("gitdir:")?.trim();
        let gitdir = if Path::new(gitdir_raw).is_absolute() {
            PathBuf::from(gitdir_raw)
        } else {
            crate::manager::join_git_relative_path(cwd, gitdir_raw)
        };
        return Some(gitdir.join("index"));
    }
    None
}

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn next_sequence() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::run_git;
    use crate::test_support::setup_test_repo;

    #[test]
    fn is_tree_oid_accepts_only_sha1_and_sha256_hex() {
        assert!(is_tree_oid(&"a".repeat(40)));
        assert!(is_tree_oid(&"0123456789abcdef".repeat(4)));
        assert!(is_tree_oid(&"A".repeat(40)));
        for bad in [
            "",
            "HEAD",
            "HEAD~1",
            "not-a-tree",
            "0123456789012345678901234567890123456789; rm -rf /",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
            &"a".repeat(39),
            &"a".repeat(41),
            &"a".repeat(63),
            &"a".repeat(65),
        ] {
            assert!(!is_tree_oid(bad), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn a_temporary_index_is_removed_after_the_operation() {
        let index = TempIndex::new().expect("temp index");
        let path = index.path.clone();
        std::fs::write(&path, b"index-bytes").expect("write temp index");
        assert!(path.exists());
        drop(index);
        assert!(
            !path.exists(),
            "temporary index file must be removed on Drop"
        );
    }

    #[test]
    fn temp_index_preserves_lf_and_crlf_bytes_under_autocrlf_true() {
        let (_temp, manager) = setup_test_repo();
        let root = manager.repo_root().to_path_buf();
        run_git(&root, &["config", "core.autocrlf", "true"]).expect("set autocrlf");
        std::fs::write(root.join("lf.txt"), "line one\nline two\n").expect("write lf");
        std::fs::write(root.join("crlf.txt"), "line one\r\nline two\r\n").expect("write crlf");

        let capture = TempIndex::new().expect("capture index");
        capture
            .run(&root, &["read-tree", "HEAD"])
            .expect("read-tree");
        capture.run(&root, &["add", "-A", "--", "."]).expect("add");
        let tree_oid = capture
            .run(&root, &["write-tree"])
            .expect("write-tree")
            .trim()
            .to_string();
        assert!(is_tree_oid(&tree_oid));

        std::fs::write(root.join("lf.txt"), "changed\n").expect("overwrite lf");
        std::fs::write(root.join("crlf.txt"), "changed\r\n").expect("overwrite crlf");

        let restore = TempIndex::new().expect("restore index");
        restore
            .run(&root, &["read-tree", &tree_oid])
            .expect("read-tree restore");
        restore
            .run(&root, &["checkout-index", "-a", "-f"])
            .expect("checkout-index");

        assert_eq!(
            std::fs::read_to_string(root.join("lf.txt")).expect("read lf"),
            "line one\nline two\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("crlf.txt")).expect("read crlf"),
            "line one\r\nline two\r\n"
        );
    }

    #[test]
    fn seed_from_git_index_works_for_primary_and_linked_worktree_and_handles_missing() {
        let (_temp, manager) = setup_test_repo();
        let root = manager.repo_root().to_path_buf();

        let primary_seed = TempIndex::new().expect("temp index");
        assert!(primary_seed.seed_from_git_index(&root));
        assert!(primary_seed.path.is_file());

        let wt_path = manager.worktree_path_for("ws-seed", "linked").unwrap();
        let wt = manager
            .create_worktree(crate::CreateWorktreeOptions::new(
                "ws-seed", "linked", &wt_path,
            ))
            .unwrap();
        let linked_seed = TempIndex::new().expect("temp index");
        assert!(linked_seed.seed_from_git_index(&wt.path));
        assert!(linked_seed.path.is_file());

        let empty = tempfile::TempDir::new().unwrap();
        let missing_seed = TempIndex::new().expect("temp index");
        assert!(!missing_seed.seed_from_git_index(empty.path()));
        assert!(!missing_seed.path.exists());
    }
}
