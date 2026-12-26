use serde::Deserialize;

/// Lease lifetime granted by every acquire and renew.
pub const TTL_SECS: u64 = 120;
/// How often a holder is expected to renew.
pub const RENEW_SECS: u64 = 20;
/// Extra time after expiry during which another machine still cannot take the lease.
pub const GRACE_SECS: u64 = 30;
/// How long after a move release (`release_to`) only the reserved target may acquire: the
/// releasing machine (e.g. its daemon restarted with auto-acquire on) and every other machine
/// are refused until then, so the move cannot be taken back before the target redeems it.
pub const RESERVATION_SECS: u64 = TTL_SECS;

pub const LEASE_UNSUPPORTED: &str = "LEASE_UNSUPPORTED";
/// The supervisor id names no live bot of the account (never created, or deleted).
pub const SUPERVISOR_UNKNOWN: &str = "SUPERVISOR_UNKNOWN";

/// The bot every account has; leases and requests without a bot id address it.
pub const DEFAULT_SUPERVISOR_ID: &str = "default";
/// Longest bot id; also the grammar's bound.
pub const MAX_SUPERVISOR_ID_LEN: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseError {
    /// The store has no lease tables (a read-only replica that predates schema v3).
    Unsupported,
    /// The machine is not enrolled to this account.
    NotEnrolled,
    /// The supervisor id names no live bot of the account.
    UnknownSupervisor,
    /// Another machine holds a live (or in-grace) lease.
    Held {
        holder_machine_id: String,
        expires_at: u64,
    },
    /// The released lease is reserved for another machine until `until` (a move in flight).
    Reserved {
        reserved_for: String,
        until: u64,
    },
    /// The lease is free but the candidate's checkpoint is not the last recorded one.
    CheckpointMismatch {
        expected: Option<String>,
    },
    /// Renew refused: wrong holder or fence, released row, or a fence from an older epoch.
    NotHolder,
    /// The fence space cannot advance (recorded fence from a later epoch, or counter exhausted).
    FenceExhausted,
    Store(String),
}

impl LeaseError {
    pub fn code(&self) -> &'static str {
        match self {
            LeaseError::Unsupported => LEASE_UNSUPPORTED,
            LeaseError::NotEnrolled => "LEASE_MACHINE_NOT_ENROLLED",
            LeaseError::UnknownSupervisor => SUPERVISOR_UNKNOWN,
            LeaseError::Held { .. } => "LEASE_HELD",
            LeaseError::Reserved { .. } => "LEASE_RESERVED",
            LeaseError::CheckpointMismatch { .. } => "LEASE_CHECKPOINT_MISMATCH",
            LeaseError::NotHolder => "LEASE_NOT_HOLDER",
            LeaseError::FenceExhausted => "LEASE_FENCE_EXHAUSTED",
            LeaseError::Store(_) => "LEASE_STORE_ERROR",
        }
    }
}

impl std::fmt::Display for LeaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LeaseError::Store(message) => write!(f, "{}: {message}", self.code()),
            LeaseError::Held {
                holder_machine_id,
                expires_at,
            } => write!(
                f,
                "{}: held by {holder_machine_id} until {expires_at}",
                self.code()
            ),
            LeaseError::Reserved {
                reserved_for,
                until,
            } => {
                write!(
                    f,
                    "{}: reserved for {reserved_for} until {until}",
                    self.code()
                )
            }
            _ => f.write_str(self.code()),
        }
    }
}

impl From<String> for LeaseError {
    fn from(message: String) -> Self {
        LeaseError::Store(message)
    }
}

/// The relay epoch a fence was minted in.
pub fn fence_epoch(fence: u64) -> u64 {
    fence >> 32
}

/// True when `id` matches `^[a-z][a-z0-9-]{0,31}$`.
pub fn is_valid_supervisor_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_SUPERVISOR_ID_LEN
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

/// Shared serde deserializer for required wire `supervisorId` fields: refuses `null`,
/// non-strings, malformed bot ids, and over-long (> 32 char) ids.
pub fn deserialize_supervisor_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    if is_valid_supervisor_id(&raw) {
        Ok(raw)
    } else {
        Err(serde::de::Error::custom(format!(
            "invalid supervisor id {raw:?}: expected ^[a-z][a-z0-9-]{{0,31}}$"
        )))
    }
}

/// Shared serde deserializer for optional wire `supervisorId` fields (`#[serde(default)]`
/// handles absence as `None`, meaning `default`; any present value — including `null` — must be
/// a valid bot id string).
pub fn deserialize_optional_supervisor_id<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_supervisor_id(deserializer).map(Some)
}
