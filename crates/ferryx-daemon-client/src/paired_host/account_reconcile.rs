//! Pairs every machine of the signed-in account with no registration or Connect step.
//!
//! Signing in *is* the connection. This lives in the daemon, not a UI hook, because the daemon
//! already owns the account credential, the generation-fenced inventory, and single-process
//! serialization; a hook would make a second owner and would redeem twice with two windows open.
//!
//! Nothing here polls or sleeps: a retryable failure waits for the next observed event, and a
//! terminal one parks that machine until the next sign-in or daemon restart.

use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReconcileSkip {
    pub machine_id: String,
    pub code: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReconcileReport {
    pub paired: Vec<String>,
    pub already_usable: Vec<String>,
    pub skipped: Vec<ReconcileSkip>,
    pub blocked: Option<String>,
    /// Inventory hosts the pass forgot because the account no longer lists their machine.
    /// Always serialized (never skipped): the renderer counts on every key being present.
    #[serde(default)]
    pub forgotten: Vec<String>,
}
