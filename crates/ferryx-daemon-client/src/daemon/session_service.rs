use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::worktree::model::WorktreeIdentity;

pub struct SpawnOptions {
    pub worktree: Option<WorktreeIdentity>,
    pub cwd: Option<String>,
    pub cols: u16,
    pub rows: u16,
    pub shell: Option<String>,
}

pub type WorktreeCustodyCallback = Arc<dyn Fn(&str, &Path) + Send + Sync>;

/// Internal extension kept separate because wire callers construct SpawnOptions exhaustively.
#[derive(Clone, Default)]
pub struct PaneSpawnOptions {
    pub account_id: Option<String>,
    pub resolved_account_home: Option<ferryx_terminal::spawn_env::AccountHomeEnv>,
    pub guard_snapshot_path: Option<PathBuf>,
    pub git_shim_dir: Option<PathBuf>,
    pub real_git_path: Option<PathBuf>,
    pub git_hooks_dir: Option<PathBuf>,
    pub attribution_bin: Option<PathBuf>,
    /// The variables of a `TerminalStartup::Shell`, set before everything Ferryx sets itself.
    pub shell_env: BTreeMap<String, String>,
    pub on_worktree_spawn: Option<WorktreeCustodyCallback>,
    pub on_worktree_exit: Option<WorktreeCustodyCallback>,
}

/// Pairs wire spawn options with the daemon's pane extension, which wire callers never build.
pub trait WithPaneEnv: Sized {
    fn with_pane_env(self, pane: PaneSpawnOptions) -> (Self, PaneSpawnOptions) {
        (self, pane)
    }
}

impl WithPaneEnv for SpawnOptions {}
