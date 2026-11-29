//! Newline-delimited JSON v1 wire types shared by both broker surfaces.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    lease::Purpose,
    store::{ItemId, ItemKind},
};

/// Envelope accepted on either surface. Unknown fields are rejected.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub id: String,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

/// Newline-delimited reply envelope. Secrets never appear in `result`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
}

/// Machine-readable error body.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<bool>,
}

/// Agent request envelope.
pub type AgentRequest = Envelope;
/// Agent response envelope.
pub type AgentResponse = Reply;

/// Meaning of a broker capability token.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Principal {
    Anonymous,
    Agent { name: String, capability: String },
}

impl Principal {
    /// Principal string bound into leases and audit records.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Anonymous => "anonymous",
            Self::Agent { name, .. } => name,
        }
    }
}

/// Metadata-only view of one vault item.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ItemSummary {
    pub id: ItemId,
    pub kind: ItemKind,
    pub title: String,
    pub tags: Vec<String>,
    pub origin: Option<String>,
    pub version: i64,
}

/// Response for `status`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    pub ready: bool,
    pub device_id: String,
    pub writer_epoch: u64,
    pub pending_approvals: usize,
}

/// Response for a successful `request_lease`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseGrant {
    pub lease_id: Uuid,
    pub token: String,
    pub expires_at: i64,
}

/// Response for `lease_status`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseStatus {
    pub lease_id: Uuid,
    pub active: bool,
    pub revoked: bool,
    pub expired: bool,
    pub uses: u32,
}

/// Metadata for a pending owner approval.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalInfo {
    pub id: Uuid,
    pub kind: ApprovalKind,
    pub principal: String,
    pub item_id: Option<ItemId>,
    pub requested_ttl: u64,
    pub requested_uses: u32,
}

/// Why the owner is being asked.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApprovalKind {
    RegisterAgent {
        name: String,
    },
    Lease {
        item_id: ItemId,
        purpose: WirePurpose,
        reason: String,
    },
}

/// Purpose projection sent to the owner. Never includes secret data.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WirePurpose {
    Exec {
        program_path: String,
        interpreter: bool,
    },
    Http {
        host_allow: Vec<String>,
        header_name: String,
    },
    BrowserFill {
        origin: String,
    },
    SshAskpass {
        host: String,
    },
}

impl WirePurpose {
    /// Projects a validated lease purpose to owner-visible metadata.
    #[must_use]
    pub fn from_lease(purpose: &Purpose) -> Self {
        match purpose {
            Purpose::Exec {
                program_path,
                interpreter_approved,
                ..
            } => Self::Exec {
                program_path: program_path.to_string_lossy().into_owned(),
                interpreter: *interpreter_approved,
            },
            Purpose::Http {
                host_allow,
                header_name,
                ..
            } => Self::Http {
                host_allow: host_allow.clone(),
                header_name: header_name.clone(),
            },
            Purpose::BrowserFill { origin } => Self::BrowserFill {
                origin: origin.clone(),
            },
            Purpose::SshAskpass { host } => Self::SshAskpass { host: host.clone() },
        }
    }
}

/// Result of an owner decision on a pending approval.
#[derive(Clone, Debug)]
pub enum ApprovalOutcome {
    Register {
        principal: String,
        capability: String,
    },
    Lease(LeaseGrant),
    Rejected {
        timeout: bool,
    },
}
