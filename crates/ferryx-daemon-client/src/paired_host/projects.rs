//! Native project rows as the paired-host operations report them.

use crate::{remote::machine_protocol as m, scoped_contracts::RunTarget};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    #[serde(flatten)]
    pub metadata: m::Project,
    pub remote_workspace_id: String,
    pub target: RunTarget,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Projects {
    pub revision: crate::scoped_contracts::Epoch,
    pub completeness: m::Completeness,
    pub projects: Vec<Project>,
    pub unavailable_workspace_ids: Vec<String>,
}
