//! Herdr reference-chat port. Ported from `devswha/herdr-web-ui` @
//! `54e5a1f67090cb09552d182e7e30dd0ecc314918` (MIT, `docs/chat/HERDR_LICENSE`).
//! Frozen contract: `docs/chat/herdr-port-contract.md`.

pub mod control;
pub mod files;
pub mod history;
pub mod history_delta;
pub mod input;
pub mod paired_forward;
pub mod payload;
pub mod prompts;
pub mod screen;
pub mod screen_cache;
pub mod turn_fault;
pub mod watch;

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
mod route_tests;
