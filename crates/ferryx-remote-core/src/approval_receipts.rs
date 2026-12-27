//! Owner-approval receipts for the phone's protected writes (pull-request create and squash
//! merge, Land).
//!
//! `POST /api/v1/approvals/issue` mints one receipt per confirmation the owner approved on the
//! phone. A receipt is bound to the authenticated device, the write it approves and that write's
//! confirmation digest, expires after [`APPROVAL_RECEIPT_TTL_MS`], and is single use: the first
//! presentation removes it, whether or not it matched. The write routes check it through
//! `ApprovalLedger::approves`, so a missing, forged, expired, replayed or mismatched receipt
//! always fails closed with `APPROVAL_RECEIPT_INVALID`.
//!
//! The ledger is its own private file (`approval-receipts.v1.json`) beside the remote auth store,
//! not a field of `CompanionState`: that file is `deny_unknown_fields`, so a new field there would
//! make an older daemon read the companion state as corrupt after a rollback.
//!
//! Every method is blocking. Async callers must dispatch through `ferryx_foundation::blocking::run_blocking`.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The ledger file, kept beside the remote auth store.
pub const APPROVAL_RECEIPTS_FILE: &str = "approval-receipts.v1.json";
/// How long an issued receipt stays redeemable.
pub const APPROVAL_RECEIPT_TTL_MS: u64 = 5 * 60 * 1000;
/// Unexpired receipts the ledger holds at most, so a client that issues without writing cannot
/// grow the file without bound.
pub const MAX_APPROVAL_RECEIPTS: usize = 256;
/// Longest opaque worktree label a receipt records. It is never resolved as a path.
pub const WORKTREE_LABEL_MAX_BYTES: usize = 1024;
const LEDGER_VERSION: u32 = 1;

/// The protected write a receipt approves. The wire name is `land`, `pr_create` or `pr_merge`;
/// the confirmation's own action names (`prCreate`, `prMergeSquash`) are accepted too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalOp {
    Land,
    #[serde(alias = "prCreate")]
    PrCreate,
    #[serde(alias = "prMergeSquash")]
    PrMerge,
}

/// One issued, not yet presented receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StoredApprovalReceipt {
    pub receipt_id: String,
    pub device_id: String,
    pub op: ApprovalOp,
    pub target_digest: String,
    /// What the phone showed as the target, for audit only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LedgerFile {
    version: u32,
    #[serde(default)]
    receipts: Vec<StoredApprovalReceipt>,
}

impl Default for LedgerFile {
    fn default() -> Self {
        Self {
            version: LEDGER_VERSION,
            receipts: Vec::new(),
        }
    }
}

impl LedgerFile {
    /// Drops expired receipts and reports whether anything was removed.
    fn prune(&mut self, now_ms: u64) -> bool {
        let before = self.receipts.len();
        self.receipts
            .retain(|receipt| receipt.expires_at_ms > now_ms);
        before != self.receipts.len()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ApprovalReceiptError {
    #[error("APPROVAL_REQUEST_INVALID: {0}")]
    Invalid(&'static str),
    #[error("APPROVAL_LEDGER_FULL")]
    Full,
    #[error("APPROVAL_LEDGER_CORRUPT")]
    Corrupt,
    #[error("APPROVAL_LEDGER_IO: {0}")]
    Io(#[from] std::io::Error),
    #[error("APPROVAL_LEDGER_PERMISSION: {0}")]
    Permission(String),
}

/// Whether `value` has the shape of a confirmation digest: lowercase hex SHA-256.
pub fn is_target_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// The persisted receipt ledger. Independent handles on one path are safe: every read-modify-write
/// runs under an exclusive lock on a sibling lock file.
pub struct ApprovalReceiptStore {
    path: PathBuf,
}

impl ApprovalReceiptStore {
    /// A handle on the ledger at `path`. Nothing is read or created until it is used.
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock_file(&self) -> Result<std::fs::File, ApprovalReceiptError> {
        let parent = self
            .path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "approval ledger parent")
            })?;
        std::fs::create_dir_all(parent)?;
        // Not `write_private_json`'s own `<name>.lock`: that one is taken inside the write below.
        let path = self.path.with_extension("tx.lock");
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let file = options.open(&path)?;
        ferryx_foundation::private_file::private_file(&path)
            .map_err(ApprovalReceiptError::Permission)?;
        file.lock()?;
        Ok(file)
    }

    fn read_locked(&self) -> Result<LedgerFile, ApprovalReceiptError> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(LedgerFile::default())
            }
            Err(error) => return Err(error.into()),
        };
        let ledger: LedgerFile =
            serde_json::from_slice(&bytes).map_err(|_| ApprovalReceiptError::Corrupt)?;
        if ledger.version != LEDGER_VERSION {
            return Err(ApprovalReceiptError::Corrupt);
        }
        Ok(ledger)
    }

    fn write_locked(&self, ledger: &LedgerFile) -> Result<(), ApprovalReceiptError> {
        crate::auth::write_private_json(&self.path, ledger)?;
        ferryx_foundation::private_file::private_file(&self.path)
            .map_err(ApprovalReceiptError::Permission)
    }

    /// Records a fresh receipt approving `op` on exactly `target_digest` for `device_id`.
    pub fn issue(
        &self,
        device_id: &str,
        op: ApprovalOp,
        target_digest: &str,
        worktree_path: Option<String>,
        now_ms: u64,
    ) -> Result<StoredApprovalReceipt, ApprovalReceiptError> {
        if device_id.is_empty() {
            return Err(ApprovalReceiptError::Invalid("device"));
        }
        if !is_target_digest(target_digest) {
            return Err(ApprovalReceiptError::Invalid("targetDigest"));
        }
        let worktree_path = worktree_path.filter(|label| !label.is_empty());
        if worktree_path.as_ref().is_some_and(|label| {
            label.len() > WORKTREE_LABEL_MAX_BYTES || label.chars().any(char::is_control)
        }) {
            return Err(ApprovalReceiptError::Invalid("worktreePath"));
        }
        let _lock = self.lock_file()?;
        let mut ledger = self.read_locked()?;
        ledger.prune(now_ms);
        if ledger.receipts.len() >= MAX_APPROVAL_RECEIPTS {
            return Err(ApprovalReceiptError::Full);
        }
        let receipt = StoredApprovalReceipt {
            receipt_id: uuid::Uuid::new_v4().to_string(),
            device_id: device_id.to_owned(),
            op,
            target_digest: target_digest.to_owned(),
            worktree_path,
            issued_at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(APPROVAL_RECEIPT_TTL_MS),
        };
        ledger.receipts.push(receipt.clone());
        self.write_locked(&ledger)?;
        Ok(receipt)
    }

    /// Whether `receipt_id` is an unexpired receipt issued to `device_id` approving `op` on
    /// exactly `target_digest`. A presented receipt is removed whatever the answer, so it can
    /// never approve a second write.
    pub fn consume(
        &self,
        receipt_id: &str,
        device_id: &str,
        op: ApprovalOp,
        target_digest: &str,
        now_ms: u64,
    ) -> Result<bool, ApprovalReceiptError> {
        if receipt_id.is_empty() {
            return Ok(false);
        }
        let _lock = self.lock_file()?;
        let mut ledger = self.read_locked()?;
        let mut changed = ledger.prune(now_ms);
        let approved = match ledger
            .receipts
            .iter()
            .position(|receipt| receipt.receipt_id == receipt_id)
        {
            Some(index) => {
                let receipt = ledger.receipts.remove(index);
                changed = true;
                receipt.device_id == device_id
                    && receipt.op == op
                    && receipt.target_digest == target_digest
                    && receipt.expires_at_ms > now_ms
            }
            None => false,
        };
        if changed {
            self.write_locked(&ledger)?;
        }
        Ok(approved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn store(dir: &tempfile::TempDir) -> ApprovalReceiptStore {
        ApprovalReceiptStore::new(dir.path().join(APPROVAL_RECEIPTS_FILE))
    }

    #[test]
    fn a_receipt_approves_its_own_write_once() {
        let dir = tempfile::tempdir().unwrap();
        let receipt = store(&dir)
            .issue("device-1", ApprovalOp::PrMerge, DIGEST, None, 1_000)
            .unwrap();
        // An independent handle sees the persisted receipt.
        let other = store(&dir);
        assert!(other
            .consume(
                &receipt.receipt_id,
                "device-1",
                ApprovalOp::PrMerge,
                DIGEST,
                2_000
            )
            .unwrap());
        assert!(!other
            .consume(
                &receipt.receipt_id,
                "device-1",
                ApprovalOp::PrMerge,
                DIGEST,
                2_001
            )
            .unwrap());
    }

    #[test]
    fn mismatched_expired_and_unknown_receipts_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = store(&dir);
        let other_digest = "f".repeat(64);
        for (device, op, digest) in [
            ("device-2", ApprovalOp::PrMerge, DIGEST),
            ("device-1", ApprovalOp::Land, DIGEST),
            ("device-1", ApprovalOp::PrMerge, other_digest.as_str()),
        ] {
            let receipt = ledger
                .issue("device-1", ApprovalOp::PrMerge, DIGEST, None, 0)
                .unwrap();
            assert!(!ledger
                .consume(&receipt.receipt_id, device, op, digest, 1)
                .unwrap());
            // A mismatched presentation burns the receipt.
            assert!(!ledger
                .consume(
                    &receipt.receipt_id,
                    "device-1",
                    ApprovalOp::PrMerge,
                    DIGEST,
                    2
                )
                .unwrap());
        }
        let expired = ledger
            .issue("device-1", ApprovalOp::PrMerge, DIGEST, None, 0)
            .unwrap();
        assert!(!ledger
            .consume(
                &expired.receipt_id,
                "device-1",
                ApprovalOp::PrMerge,
                DIGEST,
                APPROVAL_RECEIPT_TTL_MS
            )
            .unwrap());
        for forged in ["", "not-a-receipt", "00000000-0000-4000-8000-000000000000"] {
            assert!(!ledger
                .consume(forged, "device-1", ApprovalOp::PrMerge, DIGEST, 1)
                .unwrap());
        }
    }

    #[test]
    fn issue_validates_and_bounds_the_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = store(&dir);
        assert!(matches!(
            ledger.issue("device-1", ApprovalOp::Land, "ABC", None, 0),
            Err(ApprovalReceiptError::Invalid("targetDigest"))
        ));
        assert!(matches!(
            ledger.issue("device-1", ApprovalOp::Land, DIGEST, Some("a\nb".into()), 0),
            Err(ApprovalReceiptError::Invalid("worktreePath"))
        ));
        for _ in 0..MAX_APPROVAL_RECEIPTS {
            ledger
                .issue("device-1", ApprovalOp::Land, DIGEST, None, 0)
                .unwrap();
        }
        assert!(matches!(
            ledger.issue("device-1", ApprovalOp::Land, DIGEST, None, 0),
            Err(ApprovalReceiptError::Full)
        ));
        // Expiry frees the ledger again.
        ledger
            .issue(
                "device-1",
                ApprovalOp::Land,
                DIGEST,
                None,
                APPROVAL_RECEIPT_TTL_MS,
            )
            .unwrap();
    }

    #[test]
    fn corrupt_bytes_refuse_every_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = store(&dir);
        let receipt = ledger
            .issue("device-1", ApprovalOp::Land, DIGEST, None, 0)
            .unwrap();
        std::fs::write(ledger.path(), b"{corrupt").unwrap();
        assert!(matches!(
            ledger.consume(&receipt.receipt_id, "device-1", ApprovalOp::Land, DIGEST, 1),
            Err(ApprovalReceiptError::Corrupt)
        ));
        assert_eq!(std::fs::read(ledger.path()).unwrap(), b"{corrupt");
    }

    #[test]
    fn ops_use_the_wire_names() {
        for (op, wire) in [
            (ApprovalOp::Land, "\"land\""),
            (ApprovalOp::PrCreate, "\"pr_create\""),
            (ApprovalOp::PrMerge, "\"pr_merge\""),
        ] {
            assert_eq!(serde_json::to_string(&op).unwrap(), wire);
            assert_eq!(serde_json::from_str::<ApprovalOp>(wire).unwrap(), op);
        }
        assert_eq!(
            serde_json::from_str::<ApprovalOp>("\"prCreate\"").unwrap(),
            ApprovalOp::PrCreate
        );
        assert_eq!(
            serde_json::from_str::<ApprovalOp>("\"prMergeSquash\"").unwrap(),
            ApprovalOp::PrMerge
        );
        assert!(serde_json::from_str::<ApprovalOp>("\"commit\"").is_err());
    }
}
