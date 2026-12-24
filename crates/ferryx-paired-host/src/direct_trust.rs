//! Machine id validation shared by the direct wire format and the backend's trust store, which
//! re-exports both items.

const MAX_MACHINE_ID: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TrustError {
    #[error("invalid machine id")]
    InvalidMachineId,
    #[error("invalid ed25519 public key")]
    InvalidKey,
    #[error("direct trust store unavailable: {0}")]
    Io(String),
    #[error("direct trust store is corrupt")]
    Corrupt,
    #[error("a different key is already pinned for this machine; pass --replace")]
    PinConflict,
    #[error("a manual pin exists for this machine; account keys never override it")]
    ManualPinWins,
    #[error("account key change requires a strictly newer enrollment epoch")]
    StaleEpoch,
    #[error("this machine was revoked; only a manual provision can trust it again")]
    Revoked,
}

pub fn validate_machine_id(machine_id: &str) -> Result<(), TrustError> {
    let ok = !machine_id.is_empty()
        && machine_id.len() <= MAX_MACHINE_ID
        && machine_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'));
    ok.then_some(()).ok_or(TrustError::InvalidMachineId)
}
