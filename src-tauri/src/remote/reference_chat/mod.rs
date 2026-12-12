//! Herdr reference-chat port. Ported from `devswha/herdr-web-ui` @
//! `54e5a1f67090cb09552d182e7e30dd0ecc314918` (MIT, `docs/chat/HERDR_LICENSE`).
//! Frozen contract: `docs/chat/herdr-port-contract.md`.
//!
//! Registration rule for later lanes: the integration owner adds **one** `pub mod <name>;`
//! line for a completed module in the same change that adds its file, and never declares a
//! module whose file does not exist yet. Task 1 registered [`types`] only; task 13, the sole
//! backend integration owner, registers every authored lane below in the same change that
//! wires them onto the existing remote routes.

pub mod control;
pub mod files;
pub mod history;
pub mod history_antigravity;
pub mod history_claude;
pub mod history_cline;
pub mod history_copilot;
pub mod history_crush;
pub mod history_cursor;
pub mod history_delta;
pub mod history_gjc;
pub mod history_grok;
pub mod history_kimi;
pub mod history_omo;
pub mod history_omp;
pub mod history_opencode;
pub mod history_parse;
pub mod history_pi;
pub mod human_draft;
pub mod input;
pub mod model_discovery;
pub mod paired_forward;
pub mod payload;
pub mod prompt_aider;
pub mod prompt_claude;
pub mod prompt_cline;
pub mod prompt_codex;
pub mod prompt_copilot;
pub mod prompt_crush;
pub mod prompt_cursor;
pub mod prompt_gjc;
pub mod prompt_grok;
pub mod prompt_kimi;
pub mod prompt_omo;
pub mod prompt_omp;
pub mod prompt_opencode;
pub mod prompt_pi;
pub mod prompts;
pub mod screen;
pub mod screen_cache;
pub mod types;
pub mod watch;

pub use types::*;

/// Route-composition regression source for the reference-chat routes (plan task 13).
#[cfg(test)]
#[path = "route_tests.rs"]
mod route_tests;
