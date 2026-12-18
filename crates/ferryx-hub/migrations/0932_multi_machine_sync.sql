-- Multi-machine scoped memory (with FTS5) and append-only session event sync.
CREATE TABLE IF NOT EXISTS synced_memories (
    memory_id TEXT PRIMARY KEY,
    scope TEXT NOT NULL CHECK(scope IN ('all_projects', 'project', 'thread')),
    project_binding TEXT,
    thread_id TEXT,
    content TEXT NOT NULL,
    origin_host_id TEXT NOT NULL,
    edited_by_user INTEGER NOT NULL DEFAULT 0,
    deleted INTEGER NOT NULL DEFAULT 0,
    revision INTEGER NOT NULL,
    content_sha256 TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_synced_memories_revision
    ON synced_memories(revision ASC);

CREATE INDEX IF NOT EXISTS idx_synced_memories_scope
    ON synced_memories(scope, project_binding, deleted);

CREATE VIRTUAL TABLE IF NOT EXISTS synced_memories_fts
    USING fts5(memory_id UNINDEXED, content);

CREATE TABLE IF NOT EXISTS synced_session_events (
    event_id TEXT PRIMARY KEY,
    thread_id TEXT NOT NULL,
    parent_thread_id TEXT,
    origin_host_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    role TEXT NOT NULL,
    content TEXT NOT NULL,
    runtime_stamp_json TEXT,
    revision INTEGER NOT NULL,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_synced_session_events_thread
    ON synced_session_events(thread_id, seq ASC);

CREATE INDEX IF NOT EXISTS idx_synced_session_events_revision
    ON synced_session_events(revision ASC);

CREATE TABLE IF NOT EXISTS sync_peer_cursors (
    peer_host_id TEXT NOT NULL,
    channel TEXT NOT NULL CHECK(channel IN ('memories', 'sessions')),
    last_revision INTEGER NOT NULL DEFAULT 0,
    last_synced_at TEXT NOT NULL,
    PRIMARY KEY (peer_host_id, channel)
);
