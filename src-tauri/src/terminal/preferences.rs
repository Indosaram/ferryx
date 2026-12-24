//! Terminal preferences live in `ferryx-terminal-types`; the scrollback budget also reads this
//! machine's memory, which only the daemon side knows.

use std::env;

pub use ferryx_terminal_types::preferences::*;

/// The configured `(budget_bytes, min_session_bytes)`: the environment overrides first, then the
/// default for this machine's physical memory ([`default_scrollback_budget`]). Both values are
/// configuration, so the admission limit `budget / min` moves with them without a rebuild.
pub fn configured_scrollback_budget() -> (usize, usize) {
    let budget = env::var(SCROLLBACK_BUDGET_ENV).ok();
    let min = env::var(MIN_SESSION_HISTORY_ENV).ok();
    let default = default_scrollback_budget(crate::daemon::resource_usage::physical_memory_bytes());
    scrollback_budget_with_default((budget.as_deref(), min.as_deref()), default)
}
