use std::time::Duration;

/// Env override for the turn-start deadline, in milliseconds.
pub const TURN_START_ENV: &str = "FERRYX_SUPERVISOR_TURN_START_MS";
pub const TURN_START_DEFAULT_MS: u64 = 20_000;
pub const TURN_START_MIN_MS: u64 = 2_000;
pub const TURN_START_MAX_MS: u64 = 120_000;

/// Parse the env override: unset or unreadable is the default, anything else is clamped.
pub fn parse_turn_start_ms(raw: Option<&str>) -> Duration {
    let ms = raw
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|ms| ms.clamp(TURN_START_MIN_MS, TURN_START_MAX_MS))
        .unwrap_or(TURN_START_DEFAULT_MS);
    Duration::from_millis(ms)
}

/// The deadline a supervisor send waits for a turn start, from `FERRYX_SUPERVISOR_TURN_START_MS`.
pub fn turn_start_deadline() -> Duration {
    parse_turn_start_ms(std::env::var(TURN_START_ENV).ok().as_deref())
}

/// How long a delivery waits for the bound pane to be observed ready before it types nothing.
pub const PANE_READY_WAIT: Duration = Duration::from_secs(10);

/// The start wait a delivery asked for: 0 is the configured default, anything else is clamped
/// like the env override.
pub fn observe_deadline(observe_ms: u64) -> Duration {
    if observe_ms == 0 {
        return turn_start_deadline();
    }
    Duration::from_millis(observe_ms.clamp(TURN_START_MIN_MS, TURN_START_MAX_MS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_turn_start_deadline_defaults_and_clamps() {
        assert_eq!(parse_turn_start_ms(None), Duration::from_millis(20_000));
        assert_eq!(
            parse_turn_start_ms(Some("not a number")),
            Duration::from_millis(20_000)
        );
        assert_eq!(parse_turn_start_ms(Some("")), Duration::from_millis(20_000));
        assert_eq!(
            parse_turn_start_ms(Some("5000")),
            Duration::from_millis(5_000)
        );
        assert_eq!(
            parse_turn_start_ms(Some(" 7000 ")),
            Duration::from_millis(7_000)
        );
        assert_eq!(
            parse_turn_start_ms(Some("10")),
            Duration::from_millis(2_000)
        );
        assert_eq!(
            parse_turn_start_ms(Some("999999")),
            Duration::from_millis(120_000)
        );
    }

    #[test]
    fn a_delivery_waits_the_asked_time_within_bounds() {
        assert_eq!(observe_deadline(0), turn_start_deadline());
        assert_eq!(observe_deadline(5_000), Duration::from_millis(5_000));
        assert_eq!(
            observe_deadline(1),
            Duration::from_millis(TURN_START_MIN_MS)
        );
        assert_eq!(
            observe_deadline(u64::MAX),
            Duration::from_millis(TURN_START_MAX_MS)
        );
    }
}
