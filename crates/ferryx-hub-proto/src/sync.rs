//! Memory sync wire constants and query/scope DTOs.

use serde::{Deserialize, Serialize};

use crate::ProtoError;

/// Largest memory exchange body accepted by a paired machine or daemon proxy.
pub const EXCHANGE_BODY_MAX: usize = 2 * 1024 * 1024;
/// Byte budget for one page of synced memory rows.
pub const EXCHANGE_PAGE_BYTES: usize = 1024 * 1024;
/// Most bytes one memory's text (content, project binding and thread id together) may hold.
pub const MEMORY_CONTENT_MAX_BYTES: usize = 64 * 1024;

/// Scope of one synced memory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    AllProjects,
    Project,
    Thread,
}

impl MemoryScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AllProjects => "all_projects",
            Self::Project => "project",
            Self::Thread => "thread",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ProtoError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all_projects" | "all-projects" | "global" => Ok(Self::AllProjects),
            "project" => Ok(Self::Project),
            "thread" => Ok(Self::Thread),
            other => Err(ProtoError::message(format!(
                "unsupported memory scope: {other}"
            ))),
        }
    }
}

/// Filter for listing/querying synced memories.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryQuery {
    pub scope: Option<String>,
    pub project_binding: Option<String>,
    pub thread_id: Option<String>,
    pub q: Option<String>,
    pub since_revision: Option<i64>,
    #[serde(default)]
    pub include_deleted: bool,
    pub limit: Option<usize>,
}
