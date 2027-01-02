//! Phase deadlines and block escalation limits (Design contract sections 2 and 9).

pub const SENDING_DEADLINE_MS: i64 = 120_000;
pub const CHECKING_DEADLINE_MS: i64 = 3_600_000;
pub const RUNNING_WALL_DEADLINE_MS: i64 = 14_400_000;

pub const HOST_UNREACHABLE_LIMIT_MS: i64 = 3_600_000;
pub const CHILD_GOAL_LIMIT_MS: i64 = 86_400_000;
pub const EXTERNAL_EVENT_LIMIT_MS: i64 = 86_400_000;
pub const CAPACITY_LIMIT_MS: i64 = 1_800_000;
pub const CHECKER_UNAVAILABLE_LIMIT_MS: i64 = 3_600_000;

pub const OBJECTION_WINDOW_MS: i64 = 300_000;
pub const PLAN_PART_OBJECTION_WINDOW_MS: i64 = 0;

pub const SETUP_MISSING_RETRY_INTERVAL_MS: i64 = 60_000;
pub const SETUP_MISSING_MAX_RETRIES: u32 = 3;

pub const REMINDER_DELAY_MS: i64 = 86_400_000;
/// The waits before the first tries of a notice nobody took, then the one that repeats.
pub const NOTICE_RETRY_MS: [i64; 3] = [10_000, 60_000, 300_000];
pub const NOTICE_RETRY_LAST_MS: i64 = 900_000;
pub const MAX_SEND_REFUSALS: u32 = 5;
pub const SEND_REFUSAL_BACKOFF_MS: i64 = 90_000;

/// `limit`, or in a debug build the value of `FERRYX_WORK_LIMITS_MS`, which the end-to-end script
/// sets to see a limit pass within seconds.
#[must_use]
pub fn effective_ms(limit: i64) -> i64 {
    if cfg!(debug_assertions) {
        std::env::var("FERRYX_WORK_LIMITS_MS")
            .ok()
            .and_then(|raw| parse_override_ms(&raw))
            .unwrap_or(limit)
    } else {
        limit
    }
}

fn parse_override_ms(raw: &str) -> Option<i64> {
    raw.trim().parse().ok().filter(|ms| *ms > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_override_rejects_non_positive() {
        assert_eq!(parse_override_ms("250"), Some(250));
        assert_eq!(parse_override_ms(" 1500 "), Some(1500));
        assert_eq!(parse_override_ms("0"), None);
        assert_eq!(parse_override_ms("-10"), None);
        assert_eq!(parse_override_ms("abc"), None);
    }
}
