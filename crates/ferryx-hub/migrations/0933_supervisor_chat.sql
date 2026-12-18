-- Unified Supervisor Chat Interface (threads, delegated child-thread folding, and turns)

CREATE TABLE IF NOT EXISTS supervisor_chat_threads (
    thread_id TEXT PRIMARY KEY,
    parent_thread_id TEXT,
    title TEXT NOT NULL,
    project_binding TEXT,
    workspace_path TEXT,
    host_id TEXT NOT NULL,
    harness_id TEXT NOT NULL,
    model_override TEXT,
    permission_mode TEXT NOT NULL DEFAULT 'supervised',
    status TEXT NOT NULL DEFAULT 'active',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_supervisor_chat_threads_parent
    ON supervisor_chat_threads (parent_thread_id, updated_at DESC);

CREATE INDEX IF NOT EXISTS idx_supervisor_chat_threads_project
    ON supervisor_chat_threads (project_binding, updated_at DESC);

CREATE TABLE IF NOT EXISTS supervisor_chat_turns (
    turn_id TEXT PRIMARY KEY,
    thread_id TEXT NOT NULL,
    role TEXT NOT NULL,
    content TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'completed',
    stamp_id TEXT,
    recalled_memory_ids_json TEXT NOT NULL DEFAULT '[]',
    duration_ms INTEGER,
    error TEXT,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_supervisor_chat_turns_thread
    ON supervisor_chat_turns (thread_id, created_at ASC);
