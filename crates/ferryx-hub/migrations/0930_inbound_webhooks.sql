-- Inbound webhook registrations and replay-protection delivery ledger (webhooks.rs).
-- Webhook signing secrets are encrypted at rest with the local 0600 hub key
-- (ChaCha20-Poly1305, AAD-bound to the hook id). Deliveries are deduplicated by
-- delivery_id and pruned after 7 days.
CREATE TABLE IF NOT EXISTS inbound_webhooks (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    secret_ciphertext BLOB NOT NULL,
    provider TEXT NOT NULL CHECK (provider IN ('github', 'generic')),
    target_kind TEXT NOT NULL CHECK (target_kind IN ('lane', 'cron')),
    target_id TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS inbound_webhooks_target
    ON inbound_webhooks (target_kind, target_id);

CREATE TABLE IF NOT EXISTS webhook_deliveries (
    delivery_id TEXT PRIMARY KEY,
    hook_id TEXT NOT NULL REFERENCES inbound_webhooks(id) ON DELETE CASCADE,
    received_at TEXT NOT NULL,
    status TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS webhook_deliveries_received_at
    ON webhook_deliveries (received_at);

CREATE INDEX IF NOT EXISTS webhook_deliveries_hook_received
    ON webhook_deliveries (hook_id, received_at);
