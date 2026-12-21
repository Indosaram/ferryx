//! Pure cross-platform Ferryx v5 Handover Transaction State Machine and Idempotency Ledger.
//!
//! Extracted from `src-tauri/src/daemon/handover_transaction.rs` without `#![cfg(unix)]`.

#[cfg(all(feature = "serde", not(kani)))]
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

/// Lifecycle states of a Ferryx v5 handover transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(all(feature = "serde", not(kani)), serde(rename_all = "snake_case"))]
pub enum HandoverState {
    /// Normal daemon operation; no handover in progress, or rolled back.
    Active,
    /// Handshake completed; negotiating inventory and preparing freeze.
    Preparing,
    /// Predecessor mutation/session I/O frozen; inventories locked.
    Frozen,
    /// Frame and descriptor transfer in progress.
    Transferring,
    /// All sessions/FDs transferred and verified in staging; awaiting commit challenge/ACK.
    CommitReady,
    /// Final commit ACK exchanged and verified; ownership transfer irreversible. Predecessor retired.
    Retired,
}

impl HandoverState {
    /// Returns true if this state is a pre-commit state capable of rolling back to `Active`.
    pub fn is_pre_commit(&self) -> bool {
        matches!(
            self,
            Self::Preparing | Self::Frozen | Self::Transferring | Self::CommitReady
        )
    }

    /// Returns true if this state is the irreversible post-commit terminal state.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Retired)
    }

    /// Checks whether transitioning from `self` to `target` is allowed by the protocol rules.
    pub fn can_transition_to(&self, target: HandoverState) -> bool {
        match (self, target) {
            // Forward progression
            (Self::Active, Self::Preparing) => true,
            (Self::Preparing, Self::Frozen) => true,
            (Self::Frozen, Self::Transferring) => true,
            (Self::Transferring, Self::CommitReady) => true,
            (Self::CommitReady, Self::Retired) => true,
            // Pre-commit rollbacks to Active
            (Self::Preparing, Self::Active) => true,
            (Self::Frozen, Self::Active) => true,
            (Self::Transferring, Self::Active) => true,
            (Self::CommitReady, Self::Active) => true,
            // All other transitions forbidden
            _ => false,
        }
    }
}

/// Kind of session transferred during handover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(all(feature = "serde", not(kani)), serde(rename_all = "snake_case"))]
pub enum SessionKind {
    Pty,
    DirectSsh,
    PairedDaemon,
}

/// Logical role of a file descriptor transferred across the handover socket via `SCM_RIGHTS`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(
    all(feature = "serde", not(kani)),
    serde(tag = "role", rename_all = "snake_case")
)]
pub enum FdRole {
    CanonicalListener,
    LegacyDaemonLock,
    PersistentDaemonLock,
    PtyMaster {
        session_id: String,
    },
    SshControlStdin {
        session_id: String,
    },
    SshControlStdout {
        session_id: String,
    },
    SshControlStderr {
        session_id: String,
    },
    SshReaderStdin {
        session_id: String,
    },
    SshReaderStdout {
        session_id: String,
    },
    SshReaderStderr {
        session_id: String,
    },
    Custom {
        name: String,
        session_id: Option<String>,
    },
}

impl FdRole {
    pub fn canonical_listener() -> Self {
        Self::CanonicalListener
    }

    pub fn legacy_daemon_lock() -> Self {
        Self::LegacyDaemonLock
    }

    pub fn persistent_daemon_lock() -> Self {
        Self::PersistentDaemonLock
    }

    pub fn pty_master(session_id: impl Into<String>) -> Self {
        Self::PtyMaster {
            session_id: session_id.into(),
        }
    }

    pub fn ssh_control_stdin(session_id: impl Into<String>) -> Self {
        Self::SshControlStdin {
            session_id: session_id.into(),
        }
    }

    pub fn ssh_control_stdout(session_id: impl Into<String>) -> Self {
        Self::SshControlStdout {
            session_id: session_id.into(),
        }
    }

    pub fn ssh_control_stderr(session_id: impl Into<String>) -> Self {
        Self::SshControlStderr {
            session_id: session_id.into(),
        }
    }

    pub fn ssh_reader_stdin(session_id: impl Into<String>) -> Self {
        Self::SshReaderStdin {
            session_id: session_id.into(),
        }
    }

    pub fn ssh_reader_stdout(session_id: impl Into<String>) -> Self {
        Self::SshReaderStdout {
            session_id: session_id.into(),
        }
    }

    pub fn ssh_reader_stderr(session_id: impl Into<String>) -> Self {
        Self::SshReaderStderr {
            session_id: session_id.into(),
        }
    }

    pub fn custom(name: impl Into<String>, session_id: Option<String>) -> Self {
        Self::Custom {
            name: name.into(),
            session_id,
        }
    }
}

/// An entry in the ordered session inventory declared before transfer begins.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(all(feature = "serde", not(kani)), serde(rename_all = "camelCase"))]
pub struct SessionInventoryEntry {
    pub session_id: String,
    pub session_kind: SessionKind,
    pub expected_fd_roles: Vec<FdRole>,
}

impl SessionInventoryEntry {
    pub fn new(
        session_id: impl Into<String>,
        session_kind: SessionKind,
        expected_fd_roles: Vec<FdRole>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            session_kind,
            expected_fd_roles,
        }
    }

    pub fn pty(session_id: impl Into<String>) -> Self {
        let sid = session_id.into();
        Self {
            expected_fd_roles: vec![FdRole::pty_master(&sid)],
            session_id: sid,
            session_kind: SessionKind::Pty,
        }
    }

    pub fn direct_ssh(session_id: impl Into<String>) -> Self {
        let sid = session_id.into();
        let expected_fd_roles = vec![
            FdRole::ssh_control_stdin(&sid),
            FdRole::ssh_control_stdout(&sid),
            FdRole::ssh_control_stderr(&sid),
            FdRole::ssh_reader_stdin(&sid),
            FdRole::ssh_reader_stdout(&sid),
            FdRole::ssh_reader_stderr(&sid),
        ];
        Self {
            session_id: sid,
            session_kind: SessionKind::DirectSsh,
            expected_fd_roles,
        }
    }

    pub fn paired_daemon(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            session_kind: SessionKind::PairedDaemon,
            expected_fd_roles: Vec::new(),
        }
    }
}

/// Frame identity: `(transferId, frameSequence, session ordinal, fd roles, payload digest)`.
///
/// Used for frame-level deduplication, replay of previous ACK, and conflict detection.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(all(feature = "serde", not(kani)), serde(rename_all = "camelCase"))]
pub struct FrameId {
    pub transfer_id: String,
    pub frame_sequence: u64,
    pub session_ordinal: Option<usize>,
    pub fd_roles: Vec<FdRole>,
    pub payload_digest: String,
}

impl FrameId {
    pub fn new(
        transfer_id: impl Into<String>,
        frame_sequence: u64,
        session_ordinal: Option<usize>,
        fd_roles: Vec<FdRole>,
        payload_digest: impl Into<String>,
    ) -> Self {
        Self {
            transfer_id: transfer_id.into(),
            frame_sequence,
            session_ordinal,
            fd_roles,
            payload_digest: payload_digest.into(),
        }
    }
}

/// Status recorded in a frame acknowledgment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(all(feature = "serde", not(kani)), serde(rename_all = "snake_case"))]
pub enum FrameAckStatus {
    Accepted,
    DuplicateReplayed,
}

/// Acknowledgment payload returned upon receiving a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(all(feature = "serde", not(kani)), serde(rename_all = "camelCase"))]
pub struct FrameAck {
    pub transfer_id: String,
    pub frame_sequence: u64,
    pub status: FrameAckStatus,
    pub fd_roles_accepted: Vec<FdRole>,
    pub timestamp_ms: u64,
}

/// Outcome of processing an incoming frame against the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(
    all(feature = "serde", not(kani)),
    serde(tag = "outcome", rename_all = "snake_case")
)]
pub enum FrameReceiptOutcome {
    /// Newly accepted frame; caller should stage received descriptors and send this ACK.
    Accepted(FrameAck),
    /// Duplicate frame detected with identical identity; caller must close newly received
    /// duplicate descriptors and replay this prior ACK to the sender.
    DuplicateReplayAck(FrameAck),
}

impl FrameReceiptOutcome {
    pub fn ack(&self) -> &FrameAck {
        match self {
            Self::Accepted(ack) | Self::DuplicateReplayAck(ack) => ack,
        }
    }

    pub fn is_duplicate(&self) -> bool {
        matches!(self, Self::DuplicateReplayAck(_))
    }
}

/// Decision produced by the shared frame-receipt validation kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameReceiptDecision {
    Accept { next_sequence: u64 },
    DuplicateReplay,
    TransferIdMismatch,
    FrameConflict,
    FrameOutOfOrder { expected: u64 },
    SequenceOverflow,
}

/// Record of an acknowledged frame stored in the receipt ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(all(feature = "serde", not(kani)), serde(rename_all = "camelCase"))]
pub struct FrameReceiptRecord {
    pub frame_id: FrameId,
    pub ack: FrameAck,
}

/// Receipt ledger tracking transferred frames, enforcing monotonic sequence,
/// detecting identical retries, and surfacing conflicts.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(all(feature = "serde", not(kani)), serde(rename_all = "camelCase"))]
pub struct FrameReceiptLedger {
    transfer_id: String,
    records: BTreeMap<u64, FrameReceiptRecord>,
    next_expected_sequence: u64,
}

impl FrameReceiptLedger {
    pub fn new(transfer_id: impl Into<String>) -> Self {
        Self {
            transfer_id: transfer_id.into(),
            records: BTreeMap::new(),
            next_expected_sequence: 0,
        }
    }

    pub fn new_with_initial_sequence(
        transfer_id: impl Into<String>,
        initial_sequence: u64,
    ) -> Self {
        Self {
            transfer_id: transfer_id.into(),
            records: BTreeMap::new(),
            next_expected_sequence: initial_sequence,
        }
    }

    pub fn transfer_id(&self) -> &str {
        &self.transfer_id
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn next_expected_sequence(&self) -> u64 {
        self.next_expected_sequence
    }

    pub fn get_record(&self, sequence: u64) -> Option<&FrameReceiptRecord> {
        self.records.get(&sequence)
    }

    pub fn records(&self) -> impl Iterator<Item = &FrameReceiptRecord> {
        self.records.values()
    }

    /// Records a frame using the system clock for acknowledgment timestamp.
    pub fn record_frame(&mut self, frame: FrameId) -> Result<FrameReceiptOutcome, HandoverError> {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        self.record_frame_with_timestamp(frame, now_ms)
    }

    /// Pure no-alloc decision helper shared by `record_frame_with_timestamp` and Kani proofs.
    pub(crate) fn decide_frame_receipt(
        expected_transfer_id: &str,
        has_records: bool,
        next_expected_sequence: u64,
        existing: Option<&FrameId>,
        incoming: &FrameId,
    ) -> FrameReceiptDecision {
        if incoming.transfer_id != expected_transfer_id {
            return FrameReceiptDecision::TransferIdMismatch;
        }

        let seq = incoming.frame_sequence;
        if let Some(existing_id) = existing {
            if existing_id.frame_sequence == seq {
                return if existing_id == incoming {
                    FrameReceiptDecision::DuplicateReplay
                } else {
                    FrameReceiptDecision::FrameConflict
                };
            }
        }

        // Allow 0 or 1 as starting sequence on first frame if default 0
        let expected = if !has_records && next_expected_sequence == 0 && seq == 1 {
            1
        } else {
            next_expected_sequence
        };

        if seq != expected {
            return FrameReceiptDecision::FrameOutOfOrder { expected };
        }

        match seq.checked_add(1) {
            Some(next_sequence) => FrameReceiptDecision::Accept { next_sequence },
            None => FrameReceiptDecision::SequenceOverflow,
        }
    }

    /// Records a frame with an explicit timestamp.
    ///
    /// Duplicate frames with identical `FrameId` replay the previous ACK.
    /// Same sequence with differing content produces `HandoverError::FrameConflict`.
    pub fn record_frame_with_timestamp(
        &mut self,
        frame: FrameId,
        now_ms: u64,
    ) -> Result<FrameReceiptOutcome, HandoverError> {
        let seq = frame.frame_sequence;
        let existing_id = self.records.get(&seq).map(|r| &r.frame_id);

        match Self::decide_frame_receipt(
            &self.transfer_id,
            !self.records.is_empty(),
            self.next_expected_sequence,
            existing_id,
            &frame,
        ) {
            FrameReceiptDecision::TransferIdMismatch => Err(HandoverError::TransferIdMismatch {
                expected: self.transfer_id.clone(),
                actual: frame.transfer_id,
            }),
            FrameReceiptDecision::DuplicateReplay => {
                let existing = &self.records[&seq];
                let mut replayed_ack = existing.ack.clone();
                replayed_ack.status = FrameAckStatus::DuplicateReplayed;
                Ok(FrameReceiptOutcome::DuplicateReplayAck(replayed_ack))
            }
            FrameReceiptDecision::FrameConflict => {
                let existing = &self.records[&seq];
                Err(HandoverError::FrameConflict {
                    sequence: seq,
                    recorded: Box::new(existing.frame_id.clone()),
                    incoming: Box::new(frame),
                })
            }
            FrameReceiptDecision::FrameOutOfOrder { expected } => {
                Err(HandoverError::FrameOutOfOrder {
                    expected,
                    actual: seq,
                })
            }
            FrameReceiptDecision::SequenceOverflow => {
                Err(HandoverError::SequenceOverflow { sequence: seq })
            }
            FrameReceiptDecision::Accept { next_sequence } => {
                let ack = FrameAck {
                    transfer_id: self.transfer_id.clone(),
                    frame_sequence: seq,
                    status: FrameAckStatus::Accepted,
                    fd_roles_accepted: frame.fd_roles.clone(),
                    timestamp_ms: now_ms,
                };

                let record = FrameReceiptRecord {
                    frame_id: frame,
                    ack: ack.clone(),
                };

                self.records.insert(seq, record);
                self.next_expected_sequence = next_sequence;

                Ok(FrameReceiptOutcome::Accepted(ack))
            }
        }
    }

    /// Collects all unique FD roles acknowledged across all accepted frames.
    pub fn all_received_fd_roles(&self) -> Vec<FdRole> {
        let mut roles = Vec::new();
        for record in self.records.values() {
            for role in &record.frame_id.fd_roles {
                if !roles.contains(role) {
                    roles.push(role.clone());
                }
            }
        }
        roles
    }
}

/// Summary result of a completed or in-flight handover transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(all(feature = "serde", not(kani)), serde(rename_all = "camelCase"))]
pub struct HandoverTransactionResult {
    pub transfer_id: String,
    pub client_request_id: String,
    pub state: HandoverState,
    pub sessions_count: usize,
    pub frames_received: usize,
    pub manifest_digest: Option<String>,
    pub commit_nonce: Option<String>,
}

/// The core handover transaction entity.
///
/// Encapsulates:
/// - transfer ID, client request ID, predecessor & successor PID/epoch
/// - ordered session inventory
/// - expected FD-role inventory
/// - frame receipt ledger
/// - commit nonce
/// - state machine and rollback tracking
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(all(feature = "serde", not(kani)), serde(rename_all = "camelCase"))]
pub struct HandoverTransaction {
    pub transfer_id: String,
    pub client_request_id: String,
    pub predecessor_pid: u32,
    pub predecessor_epoch: u64,
    pub successor_pid: u32,
    pub successor_epoch: u64,
    pub session_inventory: Vec<SessionInventoryEntry>,
    pub expected_fd_roles: Vec<FdRole>,
    pub frame_receipt_ledger: FrameReceiptLedger,
    pub commit_nonce: Option<String>,
    pub state: HandoverState,
    pub fingerprint: String,
    pub manifest_digest: Option<String>,
    pub rollback_reason: Option<String>,
    pub result: Option<HandoverTransactionResult>,
}

impl HandoverTransaction {
    /// Creates a new handover transaction in the `Active` state.
    pub fn new(
        transfer_id: impl Into<String>,
        client_request_id: impl Into<String>,
        predecessor_pid: u32,
        predecessor_epoch: u64,
        successor_pid: u32,
        successor_epoch: u64,
        session_inventory: Vec<SessionInventoryEntry>,
        expected_fd_roles: Vec<FdRole>,
        fingerprint: impl Into<String>,
    ) -> Self {
        let transfer_id = transfer_id.into();
        let ledger = FrameReceiptLedger::new(transfer_id.clone());
        Self {
            transfer_id,
            client_request_id: client_request_id.into(),
            predecessor_pid,
            predecessor_epoch,
            successor_pid,
            successor_epoch,
            session_inventory,
            expected_fd_roles,
            frame_receipt_ledger: ledger,
            commit_nonce: None,
            state: HandoverState::Active,
            fingerprint: fingerprint.into(),
            manifest_digest: None,
            rollback_reason: None,
            result: None,
        }
    }

    /// Convenience constructor with empty inventories.
    pub fn new_simple(
        transfer_id: impl Into<String>,
        client_request_id: impl Into<String>,
        predecessor_pid: u32,
        predecessor_epoch: u64,
        successor_pid: u32,
        successor_epoch: u64,
        fingerprint: impl Into<String>,
    ) -> Self {
        Self::new(
            transfer_id,
            client_request_id,
            predecessor_pid,
            predecessor_epoch,
            successor_pid,
            successor_epoch,
            Vec::new(),
            Vec::new(),
            fingerprint,
        )
    }

    pub fn with_session(mut self, session: SessionInventoryEntry) -> Self {
        self.session_inventory.push(session);
        self
    }

    pub fn with_expected_fd_role(mut self, role: FdRole) -> Self {
        self.expected_fd_roles.push(role);
        self
    }

    // --- Accessor methods ---

    pub fn transfer_id(&self) -> &str {
        &self.transfer_id
    }

    pub fn client_request_id(&self) -> &str {
        &self.client_request_id
    }

    pub fn predecessor_pid(&self) -> u32 {
        self.predecessor_pid
    }

    pub fn predecessor_epoch(&self) -> u64 {
        self.predecessor_epoch
    }

    pub fn successor_pid(&self) -> u32 {
        self.successor_pid
    }

    pub fn successor_epoch(&self) -> u64 {
        self.successor_epoch
    }

    pub fn session_inventory(&self) -> &[SessionInventoryEntry] {
        &self.session_inventory
    }

    pub fn ordered_session_inventory(&self) -> &[SessionInventoryEntry] {
        &self.session_inventory
    }

    pub fn expected_fd_roles(&self) -> &[FdRole] {
        &self.expected_fd_roles
    }

    pub fn expected_fd_role_inventory(&self) -> &[FdRole] {
        &self.expected_fd_roles
    }

    pub fn frame_receipt_ledger(&self) -> &FrameReceiptLedger {
        &self.frame_receipt_ledger
    }

    pub fn commit_nonce(&self) -> Option<&str> {
        self.commit_nonce.as_deref()
    }

    pub fn state(&self) -> HandoverState {
        self.state
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn manifest_digest(&self) -> Option<&str> {
        self.manifest_digest.as_deref()
    }

    pub fn rollback_reason(&self) -> Option<&str> {
        self.rollback_reason.as_deref()
    }

    /// Computes or retrieves the cached transaction execution result.
    pub fn result(&self) -> HandoverTransactionResult {
        if let Some(res) = &self.result {
            res.clone()
        } else {
            self.compute_result()
        }
    }

    pub fn compute_result(&self) -> HandoverTransactionResult {
        HandoverTransactionResult {
            transfer_id: self.transfer_id.clone(),
            client_request_id: self.client_request_id.clone(),
            state: self.state,
            sessions_count: self.session_inventory.len(),
            frames_received: self.frame_receipt_ledger.len(),
            manifest_digest: self.manifest_digest.clone(),
            commit_nonce: self.commit_nonce.clone(),
        }
    }

    /// Returns true if every declared expected FD role has been received in the ledger.
    pub fn are_all_expected_roles_received(&self) -> bool {
        let received = self.frame_receipt_ledger.all_received_fd_roles();
        self.expected_fd_roles
            .iter()
            .all(|role| received.contains(role))
    }

    fn ensure_all_expected_roles_received(&self) -> Result<(), HandoverError> {
        let received = self.frame_receipt_ledger.all_received_fd_roles();
        let missing: Vec<FdRole> = self
            .expected_fd_roles
            .iter()
            .filter(|role| !received.contains(role))
            .cloned()
            .collect();
        if !missing.is_empty() {
            return Err(HandoverError::MissingExpectedFdRoles { missing });
        }
        Ok(())
    }

    // --- State machine transition methods ---

    /// Transitions `Active -> Preparing`.
    pub fn prepare(&mut self) -> Result<(), HandoverError> {
        self.transition_to(HandoverState::Preparing)
    }

    /// Transitions `Preparing -> Frozen`, locking inventories and recording manifest digest.
    pub fn freeze(&mut self, manifest_digest: Option<String>) -> Result<(), HandoverError> {
        if !self.state.can_transition_to(HandoverState::Frozen) {
            return Err(HandoverError::InvalidTransition {
                from: self.state,
                to: HandoverState::Frozen,
                reason: format!(
                    "cannot freeze transaction in state {:?}; expected Preparing",
                    self.state
                ),
            });
        }
        self.manifest_digest = manifest_digest;
        self.state = HandoverState::Frozen;
        Ok(())
    }

    /// Transitions `Frozen -> Transferring`.
    pub fn start_transfer(&mut self) -> Result<(), HandoverError> {
        self.transition_to(HandoverState::Transferring)
    }

    /// Records an incoming frame in the ledger during the `Transferring` state.
    pub fn record_frame(&mut self, frame: FrameId) -> Result<FrameReceiptOutcome, HandoverError> {
        if self.state != HandoverState::Transferring {
            return Err(HandoverError::InvalidState {
                current: self.state,
                expected: HandoverState::Transferring,
            });
        }
        self.frame_receipt_ledger.record_frame(frame)
    }

    /// Transitions `Transferring -> CommitReady`, storing the one-time commit challenge nonce.
    pub fn mark_commit_ready(
        &mut self,
        commit_nonce: impl Into<String>,
    ) -> Result<(), HandoverError> {
        if !self.state.can_transition_to(HandoverState::CommitReady) {
            return Err(HandoverError::InvalidTransition {
                from: self.state,
                to: HandoverState::CommitReady,
                reason: format!(
                    "cannot mark commit ready in state {:?}; expected Transferring",
                    self.state
                ),
            });
        }
        let nonce = commit_nonce.into();
        if nonce.trim().is_empty() {
            return Err(HandoverError::EmptyCommitNonce);
        }
        self.ensure_all_expected_roles_received()?;
        self.commit_nonce = Some(nonce);
        self.state = HandoverState::CommitReady;
        Ok(())
    }

    /// Transitions `CommitReady -> Retired`, verifying the provided commit nonce.
    ///
    /// This is the irreversible ownership transfer point.
    pub fn commit(
        &mut self,
        commit_nonce: &str,
    ) -> Result<HandoverTransactionResult, HandoverError> {
        if !self.state.can_transition_to(HandoverState::Retired) {
            return Err(HandoverError::InvalidTransition {
                from: self.state,
                to: HandoverState::Retired,
                reason: format!(
                    "cannot commit transaction in state {:?}; expected CommitReady",
                    self.state
                ),
            });
        }
        self.ensure_all_expected_roles_received()?;
        match &self.commit_nonce {
            Some(expected) if expected == commit_nonce => {
                self.state = HandoverState::Retired;
                let res = self.compute_result();
                self.result = Some(res.clone());
                Ok(res)
            }
            Some(expected) => Err(HandoverError::CommitNonceMismatch {
                expected: expected.clone(),
                actual: commit_nonce.to_string(),
            }),
            None => Err(HandoverError::MissingCommitNonce),
        }
    }

    /// Rolls back the transaction from any pre-commit state (`Preparing`, `Frozen`,
    /// `Transferring`, `CommitReady`) to `Active`.
    ///
    /// Rollback from `Retired` is strictly forbidden.
    /// Rollback when already `Active` is rejected as an invalid transition.
    pub fn rollback(&mut self, reason: impl Into<String>) -> Result<(), HandoverError> {
        if self.state == HandoverState::Retired {
            return Err(HandoverError::AlreadyCommitted);
        }
        if self.state == HandoverState::Active {
            return Err(HandoverError::InvalidTransition {
                from: HandoverState::Active,
                to: HandoverState::Active,
                reason: "transaction is already in Active state; cannot rollback".to_string(),
            });
        }
        self.rollback_reason = Some(reason.into());
        self.state = HandoverState::Active;
        Ok(())
    }

    /// Generic state transition validator and applicator.
    pub fn transition_to(&mut self, target: HandoverState) -> Result<(), HandoverError> {
        if !self.state.can_transition_to(target) {
            return Err(HandoverError::InvalidTransition {
                from: self.state,
                to: target,
                reason: format!(
                    "transition from {:?} to {:?} is not permitted",
                    self.state, target
                ),
            });
        }

        if target == HandoverState::Active {
            return self.rollback("transition_to(Active)");
        }

        if target == HandoverState::Retired {
            return Err(HandoverError::InvalidTransition {
                from: self.state,
                to: target,
                reason:
                    "direct transition to Retired is forbidden; use commit() with a verified nonce"
                        .to_string(),
            });
        }

        self.state = target;
        Ok(())
    }

    /// Checks transaction-level idempotency against `client_request_id` and `fingerprint`.
    ///
    /// Returns:
    /// - `Ok(true)` if identical (`client_request_id` and `fingerprint` match).
    /// - `Err(FingerprintConflict)` if `client_request_id` matches but fingerprint differs.
    /// - `Err(ClientRequestIdMismatch)` if `client_request_id` does not match.
    pub fn check_idempotency(
        &self,
        client_request_id: &str,
        fingerprint: &str,
    ) -> Result<bool, HandoverError> {
        if self.client_request_id != client_request_id {
            return Err(HandoverError::ClientRequestIdMismatch {
                expected: self.client_request_id.clone(),
                actual: client_request_id.to_string(),
            });
        }
        if self.fingerprint != fingerprint {
            return Err(HandoverError::FingerprintConflict {
                client_request_id: client_request_id.to_string(),
                recorded_fingerprint: self.fingerprint.clone(),
                incoming_fingerprint: fingerprint.to_string(),
            });
        }
        Ok(true)
    }
}

/// Registration outcome for idempotent transactions.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(
    all(feature = "serde", not(kani)),
    serde(tag = "status", rename_all = "snake_case")
)]
pub enum IdempotentResult {
    /// Transaction newly registered.
    New,
    /// Idempotent retry: existing transaction result replayed.
    Reused(HandoverTransactionResult),
}

/// Central idempotency ledger managing handover transactions.
///
/// Guarantees:
/// - Same `client_request_id` + same `fingerprint` reuses the transaction result.
/// - Same `client_request_id` + different `fingerprint` produces `HandoverError::FingerprintConflict`.
/// - Lookup by either `client_request_id` or `transfer_id`.
#[derive(Debug, Clone, Default)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(all(feature = "serde", not(kani)), serde(rename_all = "camelCase"))]
pub struct HandoverIdempotencyLedger {
    transactions: HashMap<String, HandoverTransaction>,
    transfer_to_client: HashMap<String, String>,
}

impl HandoverIdempotencyLedger {
    pub fn new() -> Self {
        Self {
            transactions: HashMap::new(),
            transfer_to_client: HashMap::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.transactions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.transactions.is_empty()
    }

    pub fn get(&self, client_request_id: &str) -> Option<&HandoverTransaction> {
        self.transactions.get(client_request_id)
    }

    pub fn get_mut(&mut self, client_request_id: &str) -> Option<&mut HandoverTransaction> {
        self.transactions.get_mut(client_request_id)
    }

    pub fn get_by_transfer_id(&self, transfer_id: &str) -> Option<&HandoverTransaction> {
        let client_req_id = self.transfer_to_client.get(transfer_id)?;
        self.transactions.get(client_req_id)
    }

    pub fn get_mut_by_transfer_id(
        &mut self,
        transfer_id: &str,
    ) -> Option<&mut HandoverTransaction> {
        let client_req_id = self.transfer_to_client.get(transfer_id)?.clone();
        self.transactions.get_mut(&client_req_id)
    }

    /// Registers a new transaction or reuses an existing transaction if `client_request_id`
    /// and `fingerprint` match.
    ///
    /// - Returns `Ok(IdempotentResult::New)` if newly registered.
    /// - Returns `Ok(IdempotentResult::Reused(result))` on identical retry.
    /// - Returns `Err(HandoverError::FingerprintConflict)` if fingerprint differs.
    pub fn register_or_reuse(
        &mut self,
        transaction: HandoverTransaction,
    ) -> Result<IdempotentResult, HandoverError> {
        let client_req_id = transaction.client_request_id.clone();
        let fingerprint = transaction.fingerprint.clone();

        if let Some(existing) = self.transactions.get(&client_req_id) {
            if existing.fingerprint != fingerprint {
                return Err(HandoverError::FingerprintConflict {
                    client_request_id: client_req_id,
                    recorded_fingerprint: existing.fingerprint.clone(),
                    incoming_fingerprint: fingerprint,
                });
            }
            return Ok(IdempotentResult::Reused(existing.result()));
        }

        let transfer_id = transaction.transfer_id.clone();
        self.transfer_to_client
            .insert(transfer_id, client_req_id.clone());
        self.transactions.insert(client_req_id, transaction);
        Ok(IdempotentResult::New)
    }

    /// Checks whether a request with `client_request_id` has been recorded.
    ///
    /// - `Ok(None)`: not yet seen.
    /// - `Ok(Some(result))`: seen with matching fingerprint, returns replayed result.
    /// - `Err(FingerprintConflict)`: seen with different fingerprint.
    pub fn check_idempotency(
        &self,
        client_request_id: &str,
        fingerprint: &str,
    ) -> Result<Option<HandoverTransactionResult>, HandoverError> {
        if let Some(existing) = self.transactions.get(client_request_id) {
            if existing.fingerprint != fingerprint {
                return Err(HandoverError::FingerprintConflict {
                    client_request_id: client_request_id.to_string(),
                    recorded_fingerprint: existing.fingerprint.clone(),
                    incoming_fingerprint: fingerprint.to_string(),
                });
            }
            return Ok(Some(existing.result()));
        }
        Ok(None)
    }

    /// Records a frame for the specified transfer via the ledger, with duplicate-detect
    /// and replay-previous-ACK semantics.
    pub fn record_frame(&mut self, frame: FrameId) -> Result<FrameReceiptOutcome, HandoverError> {
        let transfer_id = frame.transfer_id.clone();
        let client_req_id = self
            .transfer_to_client
            .get(&transfer_id)
            .cloned()
            .ok_or_else(|| HandoverError::UnknownTransferId(transfer_id.clone()))?;

        let tx = self
            .transactions
            .get_mut(&client_req_id)
            .ok_or_else(|| HandoverError::UnknownTransferId(transfer_id))?;

        tx.record_frame(frame)
    }
}

/// Errors originating from handover state transitions, ledger tracking, or protocol mismatches.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
#[cfg_attr(
    all(feature = "serde", not(kani)),
    serde(tag = "error", rename_all = "snake_case")
)]
pub enum HandoverError {
    InvalidTransition {
        from: HandoverState,
        to: HandoverState,
        reason: String,
    },
    InvalidState {
        current: HandoverState,
        expected: HandoverState,
    },
    AlreadyCommitted,
    FingerprintConflict {
        client_request_id: String,
        recorded_fingerprint: String,
        incoming_fingerprint: String,
    },
    ClientRequestIdMismatch {
        expected: String,
        actual: String,
    },
    UnknownTransferId(String),
    TransferIdMismatch {
        expected: String,
        actual: String,
    },
    FrameConflict {
        sequence: u64,
        recorded: Box<FrameId>,
        incoming: Box<FrameId>,
    },
    FrameOutOfOrder {
        expected: u64,
        actual: u64,
    },
    SequenceOverflow {
        sequence: u64,
    },
    MissingExpectedFdRoles {
        missing: Vec<FdRole>,
    },
    CommitNonceMismatch {
        expected: String,
        actual: String,
    },
    MissingCommitNonce,
    EmptyCommitNonce,
    Other(String),
}

impl fmt::Display for HandoverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTransition { from, to, reason } => {
                write!(
                    f,
                    "invalid handover transition from {from:?} to {to:?}: {reason}"
                )
            }
            Self::InvalidState { current, expected } => {
                write!(
                    f,
                    "invalid handover state: current is {current:?}, expected {expected:?}"
                )
            }
            Self::AlreadyCommitted => {
                write!(
                    f,
                    "handover transaction has already committed/retired; ownership transfer is irreversible"
                )
            }
            Self::FingerprintConflict {
                client_request_id,
                recorded_fingerprint,
                incoming_fingerprint,
            } => {
                write!(
                    f,
                    "clientRequestId '{client_request_id}' fingerprint conflict: recorded '{recorded_fingerprint}', incoming '{incoming_fingerprint}'"
                )
            }
            Self::ClientRequestIdMismatch { expected, actual } => {
                write!(
                    f,
                    "clientRequestId mismatch: expected '{expected}', got '{actual}'"
                )
            }
            Self::UnknownTransferId(id) => {
                write!(f, "unknown transferId '{id}'")
            }
            Self::TransferIdMismatch { expected, actual } => {
                write!(
                    f,
                    "transferId mismatch: expected '{expected}', got '{actual}'"
                )
            }
            Self::FrameConflict {
                sequence,
                recorded,
                incoming,
            } => {
                write!(
                    f,
                    "frame sequence {sequence} conflict: recorded payload digest '{}', incoming payload digest '{}'",
                    recorded.payload_digest, incoming.payload_digest
                )
            }
            Self::FrameOutOfOrder { expected, actual } => {
                write!(
                    f,
                    "frame out of order: expected sequence {expected}, got {actual}"
                )
            }
            Self::SequenceOverflow { sequence } => {
                write!(
                    f,
                    "frame sequence overflow after recording sequence {sequence}"
                )
            }
            Self::MissingExpectedFdRoles { missing } => {
                write!(f, "missing expected FD roles: {missing:?}")
            }
            Self::CommitNonceMismatch { expected, actual } => {
                write!(
                    f,
                    "commit nonce mismatch: expected '{expected}', got '{actual}'"
                )
            }
            Self::MissingCommitNonce => {
                write!(f, "commit nonce was not set on transaction")
            }
            Self::EmptyCommitNonce => {
                write!(f, "commit nonce cannot be empty")
            }
            Self::Other(msg) => write!(f, "handover error: {msg}"),
        }
    }
}

impl std::error::Error for HandoverError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn illegal_active_to_retired_jump_returns_err() {
        let mut tx = HandoverTransaction::new_simple("t-1", "r-1", 1, 10, 2, 20, "fp-1");
        let res = tx.transition_to(HandoverState::Retired);
        assert!(matches!(
            res,
            Err(HandoverError::InvalidTransition {
                from: HandoverState::Active,
                to: HandoverState::Retired,
                ..
            })
        ));
        assert_eq!(tx.state(), HandoverState::Active);

        let commit_res = tx.commit("nonce");
        assert!(matches!(
            commit_res,
            Err(HandoverError::InvalidTransition {
                from: HandoverState::Active,
                to: HandoverState::Retired,
                ..
            })
        ));
    }

    #[test]
    fn retired_state_rejects_rollback() {
        let mut tx = HandoverTransaction::new_simple("t-2", "r-2", 1, 10, 2, 20, "fp-2");
        tx.prepare().unwrap();
        tx.freeze(None).unwrap();
        tx.start_transfer().unwrap();
        tx.mark_commit_ready("nonce-1").unwrap();
        tx.commit("nonce-1").unwrap();
        assert!(tx.state().is_terminal());
        assert_eq!(
            tx.rollback("too late"),
            Err(HandoverError::AlreadyCommitted)
        );
    }

    #[test]
    fn frame_ledger_idempotency_and_conflict() {
        let mut ledger = FrameReceiptLedger::new("t-3");
        let f0 = FrameId::new("t-3", 0, Some(0), vec![FdRole::canonical_listener()], "d0");
        let out0 = ledger.record_frame_with_timestamp(f0.clone(), 100).unwrap();
        assert!(!out0.is_duplicate());
        let dup = ledger.record_frame_with_timestamp(f0, 200).unwrap();
        assert!(dup.is_duplicate());
        assert_eq!(dup.ack().status, FrameAckStatus::DuplicateReplayed);

        let conflict = FrameId::new(
            "t-3",
            0,
            Some(0),
            vec![FdRole::canonical_listener()],
            "d-bad",
        );
        assert!(matches!(
            ledger.record_frame_with_timestamp(conflict, 300),
            Err(HandoverError::FrameConflict { sequence: 0, .. })
        ));
    }

    #[test]
    fn frame_ledger_sequence_overflow_does_not_mutate_records() {
        let mut ledger = FrameReceiptLedger::new_with_initial_sequence("t-max", u64::MAX);
        let frame = FrameId::new(
            "t-max",
            u64::MAX,
            Some(0),
            vec![FdRole::canonical_listener()],
            "d-max",
        );
        let res = ledger.record_frame_with_timestamp(frame, 100);
        assert_eq!(
            res,
            Err(HandoverError::SequenceOverflow { sequence: u64::MAX })
        );
        assert!(ledger.is_empty());
        assert_eq!(ledger.next_expected_sequence(), u64::MAX);
    }

    #[test]
    fn transition_to_retired_is_rejected_even_from_commit_ready() {
        let mut tx = HandoverTransaction::new_simple("t-ret", "r-ret", 1, 10, 2, 20, "fp-ret");
        tx.prepare().unwrap();
        tx.freeze(None).unwrap();
        tx.start_transfer().unwrap();
        tx.mark_commit_ready("nonce-1").unwrap();
        let res = tx.transition_to(HandoverState::Retired);
        assert!(matches!(
            res,
            Err(HandoverError::InvalidTransition {
                from: HandoverState::CommitReady,
                to: HandoverState::Retired,
                ..
            })
        ));
        assert_eq!(tx.state(), HandoverState::CommitReady);
    }

    #[test]
    fn mark_commit_ready_and_commit_reject_missing_expected_fd_roles() {
        let mut tx = HandoverTransaction::new(
            "t-roles",
            "r-roles",
            1,
            10,
            2,
            20,
            vec![SessionInventoryEntry::pty("pty-1")],
            vec![FdRole::canonical_listener(), FdRole::pty_master("pty-1")],
            "fp-roles",
        );
        tx.prepare().unwrap();
        tx.freeze(None).unwrap();
        tx.start_transfer().unwrap();

        let f0 = FrameId::new(
            "t-roles",
            0,
            Some(0),
            vec![FdRole::canonical_listener()],
            "d0",
        );
        tx.record_frame(f0).unwrap();

        let ready_err = tx.mark_commit_ready("nonce-1").unwrap_err();
        assert_eq!(
            ready_err,
            HandoverError::MissingExpectedFdRoles {
                missing: vec![FdRole::pty_master("pty-1")],
            }
        );
        assert_eq!(tx.state(), HandoverState::Transferring);

        // Even if state were already CommitReady with missing roles, commit() must reject.
        tx.commit_nonce = Some("nonce-1".to_string());
        tx.state = HandoverState::CommitReady;
        let commit_err = tx.commit("nonce-1").unwrap_err();
        assert_eq!(
            commit_err,
            HandoverError::MissingExpectedFdRoles {
                missing: vec![FdRole::pty_master("pty-1")],
            }
        );
        assert_eq!(tx.state(), HandoverState::CommitReady);
    }
}
