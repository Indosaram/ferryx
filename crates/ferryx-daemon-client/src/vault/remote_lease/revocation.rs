//! Revocation broadcast hub mapping master revokes to [`super::VaultRevokeV1`] frames
//! and live subscribers applying revocations into [`super::RemoteVaultBroker`].

use super::VaultRevokeV1;

/// One revocation plus the sequence number that orders it.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevocationFrame {
    pub seq: u64,
    pub revoke: VaultRevokeV1,
}

/// Answer to one revocation poll.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevocationPage {
    pub seq: u64,
    /// Ring identity. A client echoes it back so a reset is detectable rather than silent.
    pub epoch: String,
    pub truncated: bool,
    pub frames: Vec<RevocationFrame>,
}
