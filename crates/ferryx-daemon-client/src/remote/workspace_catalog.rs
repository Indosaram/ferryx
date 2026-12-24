//! Private durable registration state, independent of GUI and SSH snapshots.

use serde::Deserialize;
use serde::Serialize;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DesktopLocalProject {
    pub workspace_id: String,
    pub repo_root: PathBuf,
}

/// One registered workspace as `ListCatalogProjects` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogProject {
    pub workspace_id: String,
    pub repo_root: PathBuf,
}
