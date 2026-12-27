-- Per-purpose judge failure breakers. The rate is derived from the last 50 judge_calls of
-- each semantic purpose; breaker-open rows are excluded so an open breaker cannot re-trip
-- itself. One trip and one recovery notice are claimed atomically by the notice timestamps.
CREATE TABLE IF NOT EXISTS judge_purpose_breakers (
    purpose TEXT PRIMARY KEY NOT NULL,
    opened_at TEXT NOT NULL,
    open_until TEXT NOT NULL,
    trip_baseline TEXT NOT NULL,
    trip_notice_at TEXT,
    recovery_notice_at TEXT,
    closed_at TEXT
);
