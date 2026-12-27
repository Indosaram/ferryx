-- BYOK + BYO harness/agent registry and immutable per-run RuntimeStamp log.
CREATE TABLE IF NOT EXISTS supervisor_harnesses (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('mhc', 'claude_code', 'codex', 'opencode', 'cursor', 'acp', 'custom')),
    command TEXT NOT NULL,
    args_json TEXT NOT NULL DEFAULT '[]',
    default_model TEXT,
    byok_provider TEXT,
    byok_env_var TEXT,
    permission_mode TEXT NOT NULL DEFAULT 'supervised' CHECK(permission_mode IN ('supervised', 'auto', 'plan', 'full_access')),
    enabled INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS supervisor_runtime_stamps (
    stamp_id TEXT PRIMARY KEY,
    thread_id TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    harness_id TEXT NOT NULL,
    harness_kind TEXT NOT NULL,
    cli_binary TEXT NOT NULL,
    cli_version TEXT,
    model TEXT,
    host_id TEXT NOT NULL,
    byok_provider TEXT,
    byok_env_var TEXT,
    byok_configured INTEGER NOT NULL DEFAULT 0,
    permission_mode TEXT NOT NULL,
    workspace_path TEXT,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_supervisor_runtime_stamps_thread
    ON supervisor_runtime_stamps(thread_id, created_at DESC);

CREATE INDEX IF NOT EXISTS idx_supervisor_runtime_stamps_harness
    ON supervisor_runtime_stamps(harness_id, created_at DESC);
