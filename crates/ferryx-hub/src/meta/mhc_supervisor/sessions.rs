use super::*;

pub use crate::supervisor::memory::{
    IngestOutcome, MemoryRequestError, OwnerMemory, OWNER_MEMORY_REQUESTS,
};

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

