//! Signed, hash-chained audit events. Only a broker holding [`WriterGuard`] can append.
//!
//! Append takes `&WriterGuard`, so code without a live writer lock cannot compile.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::Write,
    num::NonZeroU64,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use fs4::fs_std::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::identity::{DeviceId, Identity};

const HEX: &[u8; 16] = b"0123456789abcdef";

/// One audit event. Never contains secret values or lease tokens.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Event {
    LeaseIssued,
    LeaseUsed,
    LeaseDenied,
    Approved,
    Rejected,
    Revoked,
    ItemAdded,
    ItemUpdated,
    ItemDeleted,
    ItemHeadsCapped,
    ItemResolved,
    ItemRestored,
    DeviceAdded,
    DeviceRevoked,
    PolicyApplied,
    PolicyIntegrity,
    /// Stored agent capability map failed verification.
    CapabilityIntegrity,
    /// Identity keystore ACL fell back to platform-default access.
    AclDegraded,
    BrokerStarted,
    BrokerStopped,
}

impl Event {
    const fn as_str(&self) -> &'static str {
        match self {
            Self::LeaseIssued => "lease_issued",
            Self::LeaseUsed => "lease_used",
            Self::LeaseDenied => "lease_denied",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Revoked => "revoked",
            Self::ItemAdded => "item_added",
            Self::ItemUpdated => "item_updated",
            Self::ItemDeleted => "item_deleted",
            Self::ItemHeadsCapped => "item_heads_capped",
            Self::ItemResolved => "item_resolved",
            Self::ItemRestored => "item_restored",
            Self::DeviceAdded => "device_added",
            Self::DeviceRevoked => "device_revoked",
            Self::PolicyApplied => "policy_applied",
            Self::PolicyIntegrity => "policy_integrity",
            Self::CapabilityIntegrity => "capability_integrity",
            Self::AclDegraded => "acl_degraded",
            Self::BrokerStarted => "broker_started",
            Self::BrokerStopped => "broker_stopped",
        }
    }
}

/// Metadata recorded for an event. Optional fields are omitted from JSON.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Record {
    pub event: Event,
    pub principal: String,
    pub item_id: Option<String>,
    pub lease_id: Option<String>,
    pub purpose_kind: Option<String>,
    pub approver: Option<String>,
    pub denial_reason: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    seq: u64,
    ts: u64,
    device_id: String,
    writer_epoch: u64,
    event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    principal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    item_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lease_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    purpose_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    approver: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    denial_reason: Option<String>,
    prev_hash: String,
    sig: String,
}

impl Entry {
    fn unsigned_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    fn digest(&self) -> String {
        let unsigned = Self {
            sig: String::new(),
            ..self.clone()
        };
        hex(&Sha256::digest(unsigned.unsigned_bytes()))
    }
}

struct NewEntry<'a> {
    seq: u64,
    prev_hash: String,
    writer_epoch: u64,
    record: &'a Record,
}

/// Why verification failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VerifyReason {
    Malformed,
    SignatureInvalid,
    HashMismatch,
    SequenceGap,
    PreviousHashMismatch,
}

/// Audit and ownership errors.
#[derive(Debug, thiserror::Error)]
pub enum AuditError {
    #[error("another broker owns the writer lock")]
    Busy,
    #[error("audit append requires the writer lock for this home")]
    NotWriter,
    #[error("audit failure at sequence {seq}: {reason:?}")]
    Verify { seq: u64, reason: VerifyReason },
    #[error("audit I/O failed")]
    Io(#[from] std::io::Error),
    #[error("stored audit entry is malformed")]
    Malformed,
    #[error("serialized audit entry is invalid")]
    Json(#[from] serde_json::Error),
}

/// Result of a complete chain walk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VerifySummary {
    pub entries: u64,
    pub files: u64,
}

/// Error parsing a statistics window.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("invalid audit stats window {0}")]
pub struct StatsWindowError(String);

/// One key and its count in a ranked statistics list.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CountEntry {
    pub key: String,
    pub count: usize,
}

/// Aggregate counts over one verified time window.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AuditStats {
    pub window_seconds: u64,
    pub total_events: usize,
    pub approvals: usize,
    pub denials: usize,
    pub denials_by_reason: BTreeMap<String, usize>,
    pub revocations: usize,
    pub active_leases_issued: usize,
    pub top_principals: Vec<CountEntry>,
    pub top_items: Vec<CountEntry>,
    pub machines: usize,
    pub chain_verified: bool,
}

/// Single-writer acquisition API: [`WriterLock::acquire`] returns a [`WriterGuard`].
#[derive(Debug, Default)]
pub struct WriterLock;

/// Exclusive single-writer ownership of `<home>/broker.lock`.
#[derive(Debug)]
pub struct WriterGuard {
    file: File,
    home: PathBuf,
    epoch: u64,
}

impl WriterGuard {
    /// The epoch persisted by this acquisition.
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    /// The home whose writer lock this guard owns.
    pub fn home(&self) -> &Path {
        &self.home
    }
}

impl WriterLock {
    /// Acquires broker ownership, incrementing the persisted epoch on every acquisition.
    ///
    /// # Errors
    /// Returns [`AuditError::Busy`] when another process holds the lock.
    pub fn acquire(home: &Path) -> Result<WriterGuard, AuditError> {
        fs::create_dir_all(home)?;
        let path = home.join("broker.lock");
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        if !file.try_lock_exclusive()? {
            return Err(AuditError::Busy);
        }
        let epoch_path = home.join("broker.epoch");
        let previous = match fs::read_to_string(&epoch_path) {
            Ok(text) => text
                .trim()
                .parse::<u64>()
                .map_err(|_| AuditError::Malformed)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        let epoch = previous.checked_add(1).ok_or(AuditError::Malformed)?;
        let mut state =
            serde_json::json!({ "pid": std::process::id(), "epoch": epoch }).to_string();
        state.push('\n');
        let mut file = file;
        file.set_len(0)?;
        file.write_all(state.as_bytes())?;
        file.sync_all()?;
        fs::write(&epoch_path, format!("{epoch}\n"))?;
        Ok(WriterGuard {
            file,
            home: home.to_path_buf(),
            epoch,
        })
    }
}

impl Drop for WriterGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Signed hash chain in `<home>/audit.jsonl`, rotating to `<home>/audit-<n>.jsonl`.
#[derive(Debug)]
pub struct Audit {
    home: PathBuf,
    device_id: DeviceId,
    signing: SigningKey,
    verifying: VerifyingKey,
    max_bytes: u64,
}

impl Audit {
    /// Opens an audit chain for the given broker identity and rotation limit.
    ///
    /// # Errors
    /// Returns I/O errors when the home cannot be read or created.
    pub fn open(
        home: &Path,
        identity: &Identity,
        max_bytes: NonZeroU64,
    ) -> Result<Self, AuditError> {
        fs::create_dir_all(home)?;
        Ok(Self {
            home: home.to_path_buf(),
            device_id: identity.device_id(),
            signing: identity.signing_key(),
            verifying: identity.verifying_key(),
            max_bytes: max_bytes.get(),
        })
    }

    /// Appends one event and fsyncs before returning.
    ///
    /// This method requires a live [`WriterGuard`] for the same home; without one
    /// there is no argument to pass, so an unowned append cannot compile.
    ///
    /// # Errors
    /// Returns [`AuditError::NotWriter`] without ownership and I/O errors on failure.
    pub fn append(&self, guard: &WriterGuard, record: &Record) -> Result<(), AuditError> {
        self.append_at(guard, now_secs()?, record)
    }

    /// Appends one event with an explicit UNIX timestamp in seconds.
    ///
    /// # Errors
    /// Returns [`AuditError::NotWriter`] without ownership and I/O errors on failure.
    pub fn append_at(
        &self,
        guard: &WriterGuard,
        ts: u64,
        record: &Record,
    ) -> Result<(), AuditError> {
        if guard.home != self.home {
            return Err(AuditError::NotWriter);
        }
        let last = self.last()?;
        let seq = last.as_ref().map_or(1, |entry| entry.seq + 1);
        let prev_hash = last
            .as_ref()
            .map_or_else(|| "00".repeat(32), |entry| entry.digest());
        let entry = self.sign(
            &NewEntry {
                seq,
                prev_hash,
                writer_epoch: guard.epoch(),
                record,
            },
            ts,
        );
        let line = format!(
            "{}\n",
            serde_json::to_string(&entry).map_err(|_| AuditError::Malformed)?
        );
        let should_rotate = self
            .last()?
            .is_some_and(|last| last.unsigned_bytes().len() as u64 >= self.max_bytes);
        let path = if should_rotate {
            self.rotated_path()?
        } else {
            self.current_path()?
        };
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        file.write_all(line.as_bytes())?;
        file.sync_all()?;
        Ok(())
    }

    /// Aggregates verified entries inside `[now - window, now]`.
    ///
    /// # Errors
    /// Returns [`AuditError::Verify`] for a broken chain or I/O errors.
    pub fn stats(&self, window_seconds: u64) -> Result<AuditStats, AuditError> {
        self.verify()?;
        let now = now_secs()?;
        let earliest = now.saturating_sub(window_seconds);
        let entries = self.entries()?;
        let mut stats = AuditStats {
            window_seconds,
            total_events: 0,
            approvals: 0,
            denials: 0,
            denials_by_reason: BTreeMap::new(),
            revocations: 0,
            active_leases_issued: 0,
            top_principals: Vec::new(),
            top_items: Vec::new(),
            machines: 0,
            chain_verified: true,
        };
        let mut principals: BTreeMap<String, usize> = BTreeMap::new();
        let mut items: BTreeMap<String, usize> = BTreeMap::new();
        let mut machines: BTreeSet<String> = BTreeSet::new();
        let mut issued_in_window: Vec<String> = Vec::new();
        for entry in &entries {
            if entry.ts < earliest || entry.ts > now {
                continue;
            }
            stats.total_events += 1;
            if !entry.device_id.is_empty() {
                machines.insert(entry.device_id.clone());
            }
            if let Some(principal) = &entry.principal {
                *principals.entry(principal.clone()).or_default() += 1;
            }
            if let Some(item) = &entry.item_id {
                *items.entry(item.clone()).or_default() += 1;
            }
            match entry.event.as_str() {
                "approved" => stats.approvals += 1,
                "lease_denied" | "rejected" => {
                    stats.denials += 1;
                    let reason = entry
                        .denial_reason
                        .clone()
                        .unwrap_or_else(|| "unspecified".to_owned());
                    *stats.denials_by_reason.entry(reason).or_default() += 1;
                }
                "revoked" => stats.revocations += 1,
                "lease_issued" => {
                    if let Some(lease) = &entry.lease_id {
                        issued_in_window.push(lease.clone());
                    }
                }
                _ => {}
            }
        }
        let used_leases = entries
            .iter()
            .filter_map(|entry| {
                if entry.event == "lease_used" {
                    entry.lease_id.clone()
                } else {
                    None
                }
            })
            .collect::<BTreeSet<_>>();
        stats.active_leases_issued = issued_in_window
            .into_iter()
            .filter(|lease| !used_leases.contains(lease))
            .count();
        stats.top_principals = top_counts(&principals);
        stats.top_items = top_counts(&items);
        stats.machines = machines.len();
        Ok(stats)
    }

    /// Walks every file and returns the first bad sequence, or a summary.
    ///
    /// # Errors
    /// Returns the first [`AuditError::Verify`] and I/O errors for unreadable files.
    pub fn verify(&self) -> Result<VerifySummary, AuditError> {
        let paths = self.paths()?;
        let mut expected = 1_u64;
        let mut previous: Option<Entry> = None;
        let mut entries = 0_u64;
        for path in &paths {
            let text = fs::read_to_string(path)?;
            for line in text.lines() {
                let mut entry: Entry =
                    serde_json::from_str(line).map_err(|_| AuditError::Verify {
                        seq: expected,
                        reason: VerifyReason::Malformed,
                    })?;
                if entry.seq != expected {
                    return Err(AuditError::Verify {
                        seq: entry.seq,
                        reason: VerifyReason::SequenceGap,
                    });
                }
                let expected_hash = previous
                    .as_ref()
                    .map_or_else(|| "00".repeat(32), Entry::digest);
                if entry.prev_hash != expected_hash {
                    return Err(AuditError::Verify {
                        seq: entry.seq,
                        reason: VerifyReason::PreviousHashMismatch,
                    });
                }
                let sig_bytes = decode_hex(&entry.sig).ok_or(AuditError::Malformed)?;
                let sig = Signature::from_slice(&sig_bytes).map_err(|_| AuditError::Malformed)?;
                entry.sig = String::new();
                let hash = Sha256::digest(entry.unsigned_bytes());
                if self.verifying.verify(&hash, &sig).is_err() {
                    return Err(AuditError::Verify {
                        seq: entry.seq,
                        reason: VerifyReason::SignatureInvalid,
                    });
                }
                previous = Some(entry);
                expected += 1;
                entries += 1;
            }
        }
        let files = u64::try_from(paths.len()).map_err(|_| AuditError::Malformed)?;
        Ok(VerifySummary { entries, files })
    }

    fn entries(&self) -> Result<Vec<Entry>, AuditError> {
        let mut entries = Vec::new();
        for path in self.paths()? {
            let text = fs::read_to_string(path)?;
            for line in text.lines() {
                entries.push(serde_json::from_str(line)?);
            }
        }
        Ok(entries)
    }

    fn sign(&self, entry: &NewEntry<'_>, ts: u64) -> Entry {
        let mut signed = Entry {
            seq: entry.seq,
            ts,
            device_id: self.device_id.to_string(),
            writer_epoch: entry.writer_epoch,
            event: entry.record.event.as_str().to_owned(),
            principal: Some(entry.record.principal.clone()),
            item_id: entry.record.item_id.clone(),
            lease_id: entry.record.lease_id.clone(),
            purpose_kind: entry.record.purpose_kind.clone(),
            approver: entry.record.approver.clone(),
            denial_reason: entry.record.denial_reason.clone(),
            prev_hash: entry.prev_hash.clone(),
            sig: String::new(),
        };
        let hash = Sha256::digest(signed.unsigned_bytes());
        signed.sig = hex(&self.signing.sign(&hash).to_bytes());
        signed
    }

    fn paths(&self) -> Result<Vec<PathBuf>, AuditError> {
        let base = self.home.join("audit.jsonl");
        let mut indexes = Vec::new();
        if base.exists() {
            indexes.push(0_u64);
        }
        for item in fs::read_dir(&self.home)? {
            let path = item?.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(index) = name
                .strip_prefix("audit-")
                .and_then(|rest| rest.strip_suffix(".jsonl"))
            else {
                continue;
            };
            if let Ok(index) = index.parse::<u64>() {
                indexes.push(index);
            }
        }
        indexes.sort_unstable();
        indexes.dedup();
        for (position, index) in indexes.iter().enumerate() {
            let expected = u64::try_from(position).map_err(|_| AuditError::Malformed)?;
            if *index != expected {
                return Err(AuditError::Verify {
                    seq: expected + 1,
                    reason: VerifyReason::Malformed,
                });
            }
        }
        Ok(indexes
            .into_iter()
            .map(|index| {
                if index == 0 {
                    base.clone()
                } else {
                    self.home.join(format!("audit-{index}.jsonl"))
                }
            })
            .collect())
    }

    fn current_path(&self) -> Result<PathBuf, AuditError> {
        Ok(self
            .paths()?
            .last()
            .cloned()
            .unwrap_or_else(|| self.home.join("audit.jsonl")))
    }

    fn rotated_path(&self) -> Result<PathBuf, AuditError> {
        Ok(self
            .home
            .join(format!("audit-{}.jsonl", self.paths()?.len())))
    }

    fn last(&self) -> Result<Option<Entry>, AuditError> {
        let paths = self.paths()?;
        let Some(path) = paths.last() else {
            return Ok(None);
        };
        let text = fs::read_to_string(path)?;
        Ok(text.lines().last().map(serde_json::from_str).transpose()?)
    }
}

/// Parses a duration such as `1h`, `7d`, or a count of seconds.
///
/// # Errors
/// Returns [`StatsWindowError`] for an empty, malformed, or overflowing value.
pub fn parse_stats_window(text: &str) -> Result<u64, StatsWindowError> {
    let split = text
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, unit) = text.split_at(split);
    let amount = digits
        .parse::<u64>()
        .map_err(|_| StatsWindowError(text.to_owned()))?;
    let multiplier = match unit {
        "s" | "" => 1_u64,
        "m" => 60_u64,
        "h" => 3_600_u64,
        "d" => 86_400_u64,
        _ => return Err(StatsWindowError(text.to_owned())),
    };
    amount
        .checked_mul(multiplier)
        .ok_or_else(|| StatsWindowError(text.to_owned()))
}

fn now_secs() -> Result<u64, AuditError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| AuditError::Malformed)
        .map(|duration| duration.as_secs())
}

fn top_counts(counts: &BTreeMap<String, usize>) -> Vec<CountEntry> {
    let mut ranked: Vec<CountEntry> = counts
        .iter()
        .map(|(key, &count)| CountEntry {
            key: key.clone(),
            count,
        })
        .collect();
    ranked.sort_unstable_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| left.key.cmp(&right.key))
    });
    ranked.truncate(10);
    ranked
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[usize::from(*byte >> 4)] as char);
        out.push(HEX[usize::from(*byte & 0x0f)] as char);
    }
    out
}

fn decode_hex(value: &str) -> Option<Vec<u8>> {
    if value.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(value.len() / 2);
    for pair in value.as_bytes().chunks_exact(2) {
        let high = char::from(pair[0]).to_digit(16)?;
        let low = char::from(pair[1]).to_digit(16)?;
        out.push(u8::try_from(high * 16 + low).ok()?);
    }
    Some(out)
}
