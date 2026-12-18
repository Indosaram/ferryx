-- A machine's synced-memory store: its own SQLite file, outside hub.sqlite and the checkpoint.
-- `revision` is this store's own change sequence (the exchange cursors count it); the version a
-- row carries between machines is (edited_by_user, updated_at, origin_host_id, content_sha256,
-- deleted), see `sync` module docs. `received_from` names the peer the current version came
-- from (NULL for a local write), so an exchange never sends a row back to the machine it came
-- from.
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
    updated_at TEXT NOT NULL,
    received_from TEXT
);

CREATE INDEX IF NOT EXISTS idx_synced_memories_revision
    ON synced_memories(revision ASC);

CREATE INDEX IF NOT EXISTS idx_synced_memories_scope
    ON synced_memories(scope, project_binding, deleted);

CREATE VIRTUAL TABLE IF NOT EXISTS synced_memories_fts
    USING fts5(memory_id UNINDEXED, content);

-- One row per machine this store exchanges with. On a requester `pushed_through` is the local
-- revision its pushes cover and `pulled_through` the peer's revision its pulls cover; on a
-- responder they record what the peer last sent and was served.
CREATE TABLE IF NOT EXISTS memory_sync_peers (
    peer_machine_id TEXT PRIMARY KEY,
    pulled_through INTEGER NOT NULL DEFAULT 0,
    pushed_through INTEGER NOT NULL DEFAULT 0,
    last_synced_at TEXT,
    last_error TEXT
);
