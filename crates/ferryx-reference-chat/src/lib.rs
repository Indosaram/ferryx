//! Reference chat engine, agent transcript reader, remote protocol/mirror, and paired-host
//! reference chat forwarding. `ferryx` re-exports these modules under `agent_transcript`,
//! `remote::protocol`, `remote::mirror`, and `remote::reference_chat`.

pub mod agent_transcript;
pub mod ipc_reference_chat;
pub mod mirror;
pub mod protocol;
pub mod reference_chat;
pub mod structured_pane;
