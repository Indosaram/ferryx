-- T5: spend refusal, session fences and model pins.
-- A fenced session gets no further provider turn until it is released explicitly by the owner
-- (or the hub restarts with a clean state). Offers are durable so three within ten minutes
-- fence a session even when they arrive in different processes.
CREATE TABLE IF NOT EXISTS spend_guard_offers (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_key TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('quota_reset','credit_purchase','overage_enable','account_switch','provider_switch','model_switch')),
    detail TEXT NOT NULL DEFAULT '',
    observed_at_ms INTEGER NOT NULL,
    offer_id TEXT,
    UNIQUE(session_key, offer_id)
);
CREATE INDEX IF NOT EXISTS ix_spend_guard_offers_session_time
    ON spend_guard_offers(session_key, observed_at_ms);

CREATE TABLE IF NOT EXISTS spend_guard_sessions (
    session_key TEXT PRIMARY KEY,
    fenced INTEGER NOT NULL DEFAULT 0 CHECK(fenced IN (0, 1)),
    reason TEXT NOT NULL DEFAULT '',
    overage INTEGER NOT NULL DEFAULT 0 CHECK(overage IN (0, 1)),
    quota_blocked INTEGER NOT NULL DEFAULT 0 CHECK(quota_blocked IN (0, 1)),
    fence_count INTEGER NOT NULL DEFAULT 0 CHECK(fence_count >= 0),
    notice_count INTEGER NOT NULL DEFAULT 0 CHECK(notice_count >= 0),
    updated_at_ms INTEGER NOT NULL
);

-- A lane's optional pinned model. NULL means the engine default; a non-NULL value is the only
-- provider/model a turn may report on this lane. Setting it is an owner decision, never a
-- fallback's.
ALTER TABLE lanes ADD COLUMN pinned_model TEXT;
ALTER TABLE lanes ADD COLUMN quota_blocked INTEGER NOT NULL DEFAULT 0 CHECK(quota_blocked IN (0, 1));
