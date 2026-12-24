//! Temporary git index runner for worktree snapshots and checkpoints.
//!
//! Each [`TempIndex`] allocates a unique `GIT_INDEX_FILE` inside the system temp directory and
//! removes it on [`Drop`], so snapshot operations never touch the repository's real `.git/index`
//! and a crash cannot leave a stray index inside a user's worktree.

use std::path::{Path, PathBuf};

/// A git object id: 40 (SHA-1) or 64 (SHA-256) hex characters. Anything else is refused before
/// it can reach a `git` argv.
pub(crate) fn is_tree_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// A temporary `GIT_INDEX_FILE` that is deleted when it goes out of scope.
///
/// The path is unique per snapshot and lives in the system temp dir, never in the repository, so
/// a crash cannot leave a stray index inside a user's worktree.
pub(crate) struct TempIndex {
    pub(crate) path: PathBuf,
}

impl TempIndex {
    pub(crate) fn new() -> Result<Self, ferryx_foundation::ipc_error::IpcError> {
        let unique = format!(
            "ferryx-temp-index-{}-{}.index",
            std::process::id(),
            next_sequence()
        );
        let path = std::env::temp_dir().join(unique);
        let _ = std::fs::remove_file(&path);
        Ok(Self { path })
    }

    pub(crate) fn run(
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
    use crate::worktree::git::run_git;
    use crate::worktree::tests::setup_test_repo;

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
}
