CREATE TABLE session_summaries (
    session_id TEXT PRIMARY KEY,
    summary_text TEXT NOT NULL,
    source_message_count INTEGER NOT NULL,
    source_content_hash TEXT NOT NULL,
    model_id TEXT NOT NULL,
    input_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    estimated_cost_microusd INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    dry_run_completed_at_ms INTEGER
);

CREATE TABLE summary_spend_ledger (
    reservation_id TEXT PRIMARY KEY,
    utc_day TEXT NOT NULL,
    session_id TEXT NOT NULL,
    reserved_microusd INTEGER NOT NULL,
    settled_microusd INTEGER,
    status TEXT NOT NULL CHECK(status IN ('reserved','settled','released')),
    created_at_ms INTEGER NOT NULL
);

CREATE INDEX ix_summary_spend_ledger_day_status
    ON summary_spend_ledger(utc_day, status);
