//! Durable request states shared by the obligation store and the role health readers.

/// Status of a request the owner was told to send another way: nobody continues it.
pub const REFUSED: &str = "refused";

/// The holding window: a request still unanswered after it is past its SLA
/// (`role_health::owner_turns` alerts the owner about it).
pub const REMINDER_WINDOW_SECS: i64 = 30 * 60;

/// Status of a request whose turn the owner stopped: nobody continues it.
pub const STOPPED: &str = "stopped";
