-- Daily supervisor measurements (T7). One row per UTC day, recomputed from the durable
-- source tables rather than accumulated by call sites: a late-arriving row or a rollup run
-- more than once on the same day never double-counts an event.
--
-- Timestamps in the source tables are stored as RFC 3339 strings; `substr(created_at, 1, 10)`
-- names the UTC day. Every count is a whole day of that table, not a snapshot of the hub.
CREATE TABLE IF NOT EXISTS supervisor_daily_measurements (
    day TEXT PRIMARY KEY CHECK(length(day) = 10),
    model_calls_total INTEGER NOT NULL DEFAULT 0 CHECK(model_calls_total >= 0),
    model_calls_ok INTEGER NOT NULL DEFAULT 0 CHECK(model_calls_ok >= 0),
    model_calls_failed INTEGER NOT NULL DEFAULT 0 CHECK(model_calls_failed >= 0),
    -- JSON object of typed outcome code -> failed call count, sorted by code.
    model_calls_by_cause_json TEXT NOT NULL DEFAULT '{}'
        CHECK(json_valid(model_calls_by_cause_json) AND json_type(model_calls_by_cause_json) = 'object'),
    judge_calls_total INTEGER NOT NULL DEFAULT 0 CHECK(judge_calls_total >= 0),
    -- Judge rows whose fallback was used, i.e. the decision the judge could not make.
    judge_calls_capped INTEGER NOT NULL DEFAULT 0 CHECK(judge_calls_capped >= 0),
    owner_messages_total INTEGER NOT NULL DEFAULT 0 CHECK(owner_messages_total >= 0),
    owner_messages_answered_60s INTEGER NOT NULL DEFAULT 0 CHECK(owner_messages_answered_60s >= 0),
    goals_admitted INTEGER NOT NULL DEFAULT 0 CHECK(goals_admitted >= 0),
    lanes_opened INTEGER NOT NULL DEFAULT 0 CHECK(lanes_opened >= 0),
    lanes_closed INTEGER NOT NULL DEFAULT 0 CHECK(lanes_closed >= 0),
    lanes_rejected INTEGER NOT NULL DEFAULT 0 CHECK(lanes_rejected >= 0),
    reminders_sent INTEGER NOT NULL DEFAULT 0 CHECK(reminders_sent >= 0),
    holds_confirmed INTEGER NOT NULL DEFAULT 0 CHECK(holds_confirmed >= 0),
    engine_exits INTEGER NOT NULL DEFAULT 0 CHECK(engine_exits >= 0),
    wake_latency_p50_ms INTEGER CHECK(wake_latency_p50_ms IS NULL OR wake_latency_p50_ms >= 0),
    wake_latency_p95_ms INTEGER CHECK(wake_latency_p95_ms IS NULL OR wake_latency_p95_ms >= 0),
    updated_at TEXT NOT NULL
);

-- Raw wake latencies retained for the daily percentiles: from a pending wake's due time to
-- the wake turn's settle time, or from creation to settle for an immediate wake. One row per
-- delivered wake turn, written by `supervisor/wakes.rs::settle_wakes` right after the settle
-- transaction commits; a failed insert is logged and never blocks a settle.
CREATE TABLE IF NOT EXISTS supervisor_wake_latencies (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    day TEXT NOT NULL CHECK(length(day) = 10),
    latency_ms INTEGER NOT NULL CHECK(latency_ms >= 0),
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_supervisor_wake_latencies_day
    ON supervisor_wake_latencies(day, latency_ms);
