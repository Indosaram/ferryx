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
