//! Scheduled jobs. A job runs in a `job` pane under the preset
//! [`ferryx_hub_proto::harness::unattended_preset`] proves, with no MCP server, so it reaches no
//! orchestration tools, no owner memory and no supervisor role ([`job`]).

use std::time::Duration;

/// Leads the error of a job that cannot run with the rights it is allowed.
pub const JOB_REFUSED: &str = "job refused: ";
pub use super::JOB_HELD;
/// Leads the error of a job that a limit or a fence ended after it may have done part of its
/// work: it failed and is not tried again.
pub const JOB_CUT: &str = "job cut short: ";
/// Cron turns use a tighter whole-turn ceiling (default 600s).
pub const CRON_TURN_TOTAL_TIMEOUT: Duration = Duration::from_secs(600);

/// The owner's full-access setting (`OMON_FULL_ACCESS`, on unless switched off).
fn full_access() -> bool {
    crate::hub_env::var("OMON_FULL_ACCESS").map_or(true, |value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    })
}

pub fn cron_total_timeout(value: Option<&str>) -> Duration {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        None => CRON_TURN_TOTAL_TIMEOUT,
        Some(value) => match value.parse::<u64>().ok().filter(|secs| *secs > 0) {
            Some(secs) => Duration::from_secs(secs),
            None => {
                tracing::warn!(
                    value,
                    "invalid OMON_OMO_CRON_TURN_TOTAL_TIMEOUT_SECS, expected a positive integer"
                );
                CRON_TURN_TOTAL_TIMEOUT
            }
        },
    }
}

mod job;
pub use job::{interrupt_job_panes, job_program, reconcile_job_panes, settle_job_pane, JobModel};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cron_turn_ceiling_follows_omo() {
        assert_eq!(cron_total_timeout(None), CRON_TURN_TOTAL_TIMEOUT);
        assert_eq!(cron_total_timeout(Some(" ")), CRON_TURN_TOTAL_TIMEOUT);
        assert_eq!(cron_total_timeout(Some("120")), Duration::from_secs(120));
        assert_eq!(cron_total_timeout(Some("0")), CRON_TURN_TOTAL_TIMEOUT);
        assert_eq!(cron_total_timeout(Some("later")), CRON_TURN_TOTAL_TIMEOUT);
    }
}
