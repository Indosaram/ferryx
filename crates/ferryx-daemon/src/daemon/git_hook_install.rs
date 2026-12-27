//! Installs Ferryx's managed git hook wrappers into `<data>/git-hooks/`.
//!
//! A pane's spawn environment points `core.hooksPath` at this directory through command-scope
//! `GIT_CONFIG_*` entries, so no user repository's `.git/hooks/*` or `.git/config` is ever edited.
//! The wrappers themselves are rendered by `ssh/git_hook_stage.rs`, which the remote helper shares
//! for SSH hosts; see that module for the chaining contract.
use std::path::{Path, PathBuf};

use crate::ssh::helper_runtime::git_hook_stage;

pub const GIT_HOOKS_DIR_NAME: &str = "git-hooks";

/// `<data>/git-hooks`, the directory a pane's `core.hooksPath` names.
pub fn git_hooks_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(GIT_HOOKS_DIR_NAME)
}

/// Writes every managed wrapper into `dir`, naming `exe` as the attribution executable for panes
/// whose environment lacks `FERRYX_ATTRIBUTION_BIN`. Returns how many files changed. Blocking:
/// performs disk I/O, so async callers go through `ferryx_foundation::blocking::run_blocking`.
pub fn install_git_hooks(dir: &Path, exe: &Path) -> std::io::Result<usize> {
    git_hook_stage::stage_git_hooks(dir, &exe.to_string_lossy(), cfg!(windows))
}

