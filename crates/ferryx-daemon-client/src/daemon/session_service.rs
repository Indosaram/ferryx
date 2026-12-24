
use crate::worktree::model::WorktreeIdentity;

pub struct SpawnOptions {
    pub worktree: Option<WorktreeIdentity>,
    pub cwd: Option<String>,
    pub cols: u16,
    pub rows: u16,
    pub shell: Option<String>,
}
