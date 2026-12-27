//! Herdr reference-chat port. Core modules live in `ferryx-reference-chat` and `ferryx-remote-chat`;
//! this module re-exports them at their canonical `crate::remote::reference_chat::*` paths and
//! keeps the `RemoteGatewayState` prompt restart adapter and gateway HTTP `route_tests`.

pub use ferryx_reference_chat::reference_chat::{
    control, files, history, history_delta, input, paired_forward, payload, screen, screen_cache,
    turn_fault, watch, wire,
};
pub mod prompts;

pub use ferryx_remote_chat::{
    history_antigravity, history_claude, history_cline, history_copilot, history_crush,
    history_cursor, history_gjc, history_grok, history_kimi, history_omo, history_omp,
    history_opencode, history_parse, history_pi, human_draft, model_discovery, prompt_aider,
    prompt_claude, prompt_cline, prompt_codex, prompt_copilot, prompt_crush, prompt_cursor,
    prompt_gjc, prompt_grok, prompt_kimi, prompt_omo, prompt_omp, prompt_opencode, prompt_pi,
    resolve_reference_transcript_image, transcript_image, types, DecodedReferenceImage,
};

pub use types::*;

/// Route-composition regression source for the reference-chat routes (plan task 13).
#[cfg(test)]
#[path = "route_tests.rs"]
mod route_ipc_tests;
