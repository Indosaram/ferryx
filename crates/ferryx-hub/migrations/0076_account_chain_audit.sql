-- Routing audit only; daemon profiles remain the canonical account store.
CREATE TABLE account_routing_state (
    provider TEXT PRIMARY KEY,
    round_robin_cursor INTEGER NOT NULL DEFAULT 0,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE account_routing_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    provider TEXT NOT NULL,
    lane_id TEXT,
    from_account_id TEXT,
    to_account_id TEXT NOT NULL,
    reason TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);
