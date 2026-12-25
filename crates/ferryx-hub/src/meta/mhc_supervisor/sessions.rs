use super::*;

/// The owner memory requests the engine serves on a memory-write-enabled session (mhc
/// `owner_memory.rs`, behind the `memory_receipts` and `memory_forget` capabilities).
pub const OWNER_MEMORY_REQUESTS: [&str; 3] = ["memory_receipts", "memory_forget", "memory_correct"];

/// Why an owner memory request did not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryRequestError {
    /// The engine refused it with its own typed code (`receipt_not_found`, `source_conflict`,
    /// `memory_content_retained`, ...). Nothing more is known; it is not retried.
    Refused { code: String, message: String },
    /// The engine could not be reached or broke the contract.
    Fault(SupervisorFault),
}

impl std::fmt::Display for MemoryRequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused { code, message } => write!(formatter, "{code}: {message}"),
            Self::Fault(fault) => write!(formatter, "{}: {fault}", fault.code()),
        }
    }
}

/// Native owner memory as the hub's request service uses it: receipt-backed teach, forget,
/// correct and listing, and owner-ingest of authenticated owner text.
#[async_trait]
pub trait OwnerMemory: Send + Sync {
    /// One owner memory extension request ([`OWNER_MEMORY_REQUESTS`]) on the owner-ingest
    /// session, the only memory-write-enabled role.
    async fn memory_request(&self, name: &str, data: Value) -> Result<Value, MemoryRequestError>;
    /// Authenticated owner-authored text for learning, once per source message.
    async fn ingest_owner_text(
        &self,
        source_message_id: &str,
        text: &str,
    ) -> Result<IngestOutcome, SupervisorFault>;
}

#[async_trait]
impl OwnerMemory for MhcSupervisor {
    async fn memory_request(&self, name: &str, data: Value) -> Result<Value, MemoryRequestError> {
        self.owner_memory(name, data).await
    }

    async fn ingest_owner_text(
        &self,
        source_message_id: &str,
        text: &str,
    ) -> Result<IngestOutcome, SupervisorFault> {
        self.ingest_owner(source_message_id, text).await
    }
}

/// What an owner ingest did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestOutcome {
    Learned {
        reply: String,
    },
    /// The source message was already ingested; nothing was sent.
    Duplicate,
}
