pub use ferryx_remote_gateway::remote::workspace_api::worktrees::*;

#[cfg(test)]
#[allow(unused_imports)]
use {
    super::*,
    crate::worktree::{CreateWorktreeOptions, WorkspaceRegistry, WorktreeError, WorktreeManager},
};

#[cfg(test)]
#[path = "worktree_authority_tests.rs"]
mod authority_tests;
#[cfg(all(test, unix))]
#[path = "worktree_wire_proof_tests.rs"]
mod wire_proof_tests;
#[cfg(test)]
#[path = "worktree_publication_tests.rs"]
mod publication_tests;
