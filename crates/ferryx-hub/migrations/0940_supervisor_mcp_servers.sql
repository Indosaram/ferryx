CREATE TABLE IF NOT EXISTS supervisor_mcp_servers (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    url TEXT NOT NULL,
    auth_scheme TEXT NOT NULL CHECK (auth_scheme IN ('no_auth', 'api_key', 'dcr_oauth')),
    byok_env_var TEXT,
    discovery_url TEXT,
    oauth_state TEXT,
    oauth_initiated_at TEXT,
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_supervisor_mcp_servers_enabled
    ON supervisor_mcp_servers (enabled, name);
