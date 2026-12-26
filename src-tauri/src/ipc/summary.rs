//! Desktop Tauri command shims for the opt-in rolling session summaries (T24). Pure summary
//! dry-run estimation, opt-in state helpers, and unit tests live in
//! [`ferryx_hub_runtime::ipc_summary`].

pub use ferryx_hub_runtime::ipc_summary::{
    SessionDryRunEstimate, SummaryDryRunResult, SummaryOptInState,
};

/// Estimates a summary pass for `session_id` (else for this computer's sessions) without a model
/// call, and records that the owner ran a dry run, which live passes require. Works with summaries
/// off. The transcript's line count stands in for the message count, so `newMessages` and
/// `eligible` are approximate.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn cmd_summary_dry_run_estimate(
    session_id: Option<String>,
) -> Result<SummaryDryRunResult, String> {
    ferryx_hub_runtime::ipc_summary::summary_dry_run_estimate(session_id).await
}

/// Turns the opt-in rolling summaries on or off (hub env file). Turning them on spends nothing
/// by itself: live passes still wait for a dry run and every budget gate.
#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn cmd_summary_set_enabled(enabled: bool) -> Result<SummaryOptInState, String> {
    ferryx_hub_runtime::ipc_summary::summary_set_enabled(enabled).await
}
