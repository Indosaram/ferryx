//! Broker-authenticated audit sink for `owner_ipc` device-sync operations.
//!
//! While the live `Broker` holds `<home>/broker.lock` privately, `WriterLock::acquire` cannot be
//! called a second time in the same home. This sink is constructible only with `&Broker`, which
//! proves this process holds the single-writer lock at `broker.writer_epoch()`, and appends
//! signed hash-chained entries matching `keyferryx_core::audit::Audit::verify`.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use keyferryx_core::audit::{Event, Record};
use keyferryx_core::identity::Identity;
use keyferryx_core::service::Broker;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::vault::device_sync::{AuditSink, DeviceSyncError};

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Must equal `keyferryx_core::service::broker::audit_rotation_bytes` (1 MiB). That helper is
/// private to the crate, so this sink cannot read it; if the two ever disagree, the broker's
/// writer and this sink rotate at different points and the chain forks.
const AUDIT_ROTATION_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuditEntry {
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

impl AuditEntry {
    fn unsigned_bytes(&self) -> Result<Vec<u8>, DeviceSyncError> {
        serde_json::to_vec(&Self {
            sig: String::new(),
            ..self.clone()
        })
        .map_err(|_| DeviceSyncError::Audit)
    }

    fn digest(&self) -> Result<String, DeviceSyncError> {
        Ok(encode_hex(&Sha256::digest(self.unsigned_bytes()?)))
    }
}

pub(crate) struct BrokerAuditSink<'a> {
    home: &'a Path,
    writer_epoch: u64,
    identity: &'a Identity,
    max_bytes: u64,
}

impl<'a> BrokerAuditSink<'a> {
    pub(crate) fn new(broker: &'a Broker, identity: &'a Identity) -> Self {
        Self {
            home: broker.home(),
            writer_epoch: broker.writer_epoch(),
            identity,
            max_bytes: AUDIT_ROTATION_BYTES,
        }
    }

    /// Mirrors `keyferryx_core::audit::Audit::paths`: `audit.jsonl` is index 0 and every
    /// `audit-<n>.jsonl` must be contiguous from 0. A gap is a malformed chain, not a new file.
    fn paths(&self) -> Result<Vec<PathBuf>, DeviceSyncError> {
        let base = self.home.join("audit.jsonl");
        let mut indexes = Vec::new();
        if base.exists() {
            indexes.push(0_u64);
        }
        let entries = fs::read_dir(self.home).map_err(|_| DeviceSyncError::Audit)?;
        for item in entries {
            let path = item.map_err(|_| DeviceSyncError::Audit)?.path();
            let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
                continue;
            };
            let Some(index) = name
                .strip_prefix("audit-")
                .and_then(|rest| rest.strip_suffix(".jsonl"))
                .and_then(|value| value.parse::<u64>().ok())
            else {
                continue;
            };
            indexes.push(index);
        }
        indexes.sort_unstable();
        indexes.dedup();
        for (position, index) in indexes.iter().enumerate() {
            if *index != u64::try_from(position).map_err(|_| DeviceSyncError::Audit)? {
                return Err(DeviceSyncError::Audit);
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

    fn current_path(&self) -> Result<PathBuf, DeviceSyncError> {
        Ok(self
            .paths()?
            .last()
            .cloned()
            .unwrap_or_else(|| self.home.join("audit.jsonl")))
    }

    fn rotated_path(&self) -> Result<PathBuf, DeviceSyncError> {
        Ok(self
            .home
            .join(format!("audit-{}.jsonl", self.paths()?.len())))
    }

    fn last_entry(&self, path: &Path) -> Result<Option<AuditEntry>, DeviceSyncError> {
        if !path.exists() {
            return Ok(None);
        }
        let text = fs::read_to_string(path).map_err(|_| DeviceSyncError::Audit)?;
        text.lines()
            .last()
            .map(|line| serde_json::from_str(line).map_err(|_| DeviceSyncError::Audit))
            .transpose()
    }

    fn last(&self) -> Result<Option<AuditEntry>, DeviceSyncError> {
        let Some(path) = self.paths()?.last().cloned() else {
            return Ok(None);
        };
        self.last_entry(&path)
    }
}

impl AuditSink for BrokerAuditSink<'_> {
    fn append(&self, record: &Record) -> Result<(), DeviceSyncError> {
        let last = self.last()?;
        let seq = last.as_ref().map_or(1, |entry| entry.seq.saturating_add(1));
        let prev_hash = match last.as_ref() {
            Some(entry) => entry.digest()?,
            None => "00".repeat(32),
        };
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let mut entry = AuditEntry {
            seq,
            ts,
            device_id: self.identity.device_id().to_string(),
            writer_epoch: self.writer_epoch,
            event: event_name(&record.event)?.to_owned(),
            principal: Some(record.principal.clone()),
            item_id: record.item_id.clone(),
            lease_id: record.lease_id.clone(),
            purpose_kind: record.purpose_kind.clone(),
            approver: record.approver.clone(),
            denial_reason: record.denial_reason.clone(),
            prev_hash,
            sig: String::new(),
        };
        let unsigned = serde_json::to_vec(&entry).map_err(|_| DeviceSyncError::Audit)?;
        let hash = Sha256::digest(unsigned);
        entry.sig = encode_hex(&self.identity.sign(&hash).to_bytes());
        let line = format!(
            "{}\n",
            serde_json::to_string(&entry).map_err(|_| DeviceSyncError::Audit)?
        );
        // `Audit::append_at` rotates on the size of the entry it just read, before writing the
        // new one. A sink that never rotated would write the same `seq`/`prev_hash` pair into a
        // different file than the broker's own writer and fork the chain at the boundary.
        let should_rotate = self.last()?.is_some_and(|last| {
            last.unsigned_bytes().map_or(0, |bytes| bytes.len()) as u64 >= self.max_bytes
        });
        let path = if should_rotate {
            self.rotated_path()?
        } else {
            self.current_path()?
        };
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|_| DeviceSyncError::Audit)?;
        file.write_all(line.as_bytes())
            .map_err(|_| DeviceSyncError::Audit)?;
        file.sync_all().map_err(|_| DeviceSyncError::Audit)?;
        Ok(())
    }
}

fn event_name(event: &Event) -> Result<&'static str, DeviceSyncError> {
    match event {
        Event::LeaseIssued => Ok("lease_issued"),
        Event::LeaseUsed => Ok("lease_used"),
        Event::LeaseDenied => Ok("lease_denied"),
        Event::Approved => Ok("approved"),
        Event::Rejected => Ok("rejected"),
        Event::Revoked => Ok("revoked"),
        Event::ItemAdded => Ok("item_added"),
        Event::ItemUpdated => Ok("item_updated"),
        Event::ItemDeleted => Ok("item_deleted"),
        Event::ItemHeadsCapped => Ok("item_heads_capped"),
        Event::ItemResolved => Ok("item_resolved"),
        Event::ItemRestored => Ok("item_restored"),
        Event::DeviceAdded => Ok("device_added"),
        Event::DeviceRevoked => Ok("device_revoked"),
        Event::PolicyApplied => Ok("policy_applied"),
        Event::PolicyIntegrity => Ok("policy_integrity"),
        Event::BrokerStarted => Ok("broker_started"),
        Event::BrokerStopped => Ok("broker_stopped"),
        other => {
            tracing::warn!(?other, "Unhandled non-exhaustive keyferryx audit event");
            Err(DeviceSyncError::Audit)
        }
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[usize::from(*byte >> 4)] as char);
        out.push(HEX[usize::from(*byte & 0x0f)] as char);
    }
    out
}
