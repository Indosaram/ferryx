//! Bounded, read-only Git repository discovery for machine grants.
//!
//! Breadth-first from a native directory, never following symlinks, stopping at
//! the first directory that carries a `.git` marker. Branch and linked-worktree
//! facts come from parsing `.git`/`HEAD` files only: no Git subprocess per repo.

/// Advertised under the same Machine+Control condition as `directoryBrowseV1`.
pub const REPO_DISCOVERY_CAPABILITY: &str = "repoDiscoveryV1";

pub const MAX_DEPTH: u8 = 4;
