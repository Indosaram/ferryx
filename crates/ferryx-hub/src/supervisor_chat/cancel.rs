//! Active supervisor chat turn cancellation registry (populated in Wave 1).

use serde::{Deserialize, Serialize};

/// Result of attempting to cancel an in-flight supervisor chat turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelTurnResult {
    pub cancelled: bool,
    pub status: String,
}
