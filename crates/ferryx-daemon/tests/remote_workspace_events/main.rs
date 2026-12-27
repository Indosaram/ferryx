#![allow(unused_imports, dead_code)]

#[path = "../remote_support/mod.rs"]
mod remote_support;

pub use remote_support::*;

mod workspace_api_tests;
mod workspace_api_probe_tests;
mod worktree_authority_tests;
mod worktree_publication_tests;
#[cfg(unix)]
mod worktree_wire_proof_tests;
mod desktop_reference_chat_tests;
mod reference_chat_query_tests;
mod journal_contention_tests;
mod journal_spawn_contention_tests;
mod machine_event_cancellation_tests;
#[cfg(unix)]
mod machine_event_prompt_push_tests;
mod machine_event_snapshot_race_tests;
mod machine_grid_tests;
