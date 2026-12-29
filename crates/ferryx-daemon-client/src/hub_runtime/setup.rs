//! Automatic supervisor setup: the one owner action that records the owner's setup choices,
//! restarts the hub generation in-process so the engine starts (never the daemon, so PTY sessions stay up), creates the owner identity and maps
//! the requested projects. Every step is idempotent; the answer is the shared SetupStatus.

use serde::Deserialize;
use serde::Serialize;

/// One project the owner asked setup to map: a display name and a local checkout path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupProject {
    #[serde(default)]
    pub name: String,
    pub path: String,
}
