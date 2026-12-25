CREATE TABLE _inbound_webhooks_scratch AS
    SELECT rowid AS _rowid, id, name, secret_ciphertext, provider, target_kind, target_id, enabled, created_at
      FROM inbound_webhooks;

CREATE TABLE _webhook_deliveries_scratch AS
    SELECT rowid AS _rowid, delivery_id, hook_id, received_at, status
      FROM webhook_deliveries;

DROP TABLE webhook_deliveries;
DROP TABLE inbound_webhooks;

CREATE TABLE inbound_webhooks (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    secret_ciphertext BLOB NOT NULL,
    provider TEXT NOT NULL CHECK (provider IN ('github', 'generic')),
    target_kind TEXT NOT NULL CHECK (target_kind IN ('lane', 'cron', 'supervisor_thread')),
    target_id TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at TEXT NOT NULL
);
CREATE INDEX inbound_webhooks_target
    ON inbound_webhooks (target_kind, target_id);

INSERT INTO inbound_webhooks (rowid, id, name, secret_ciphertext, provider, target_kind, target_id, enabled, created_at)
    SELECT _rowid, id, name, secret_ciphertext, provider, target_kind, target_id, enabled, created_at
      FROM _inbound_webhooks_scratch;

CREATE TABLE webhook_deliveries (
    delivery_id TEXT PRIMARY KEY,
    hook_id TEXT NOT NULL REFERENCES inbound_webhooks(id) ON DELETE CASCADE,
    received_at TEXT NOT NULL,
    status TEXT NOT NULL
);
CREATE INDEX webhook_deliveries_received_at
    ON webhook_deliveries (received_at);
CREATE INDEX webhook_deliveries_hook_received
    ON webhook_deliveries (hook_id, received_at);

INSERT INTO webhook_deliveries (rowid, delivery_id, hook_id, received_at, status)
    SELECT _rowid, delivery_id, hook_id, received_at, status
      FROM _webhook_deliveries_scratch;

DROP TABLE _webhook_deliveries_scratch;
DROP TABLE _inbound_webhooks_scratch;
