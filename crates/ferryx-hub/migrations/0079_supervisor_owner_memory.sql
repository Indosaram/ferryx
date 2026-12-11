-- Hub-side owner memory (supervisor parity T4). Additive: one new table and two new columns of
-- supervisor_daily_measurements; every existing table, index and trigger is unchanged.
--
-- supervisor_owner_memory keeps what the supervisor knows about its owner as plain rows the hub
-- writes deterministically: the core files of the owner's agent memory (system, people), owner
-- preferences recognized in owner messages, and the facts a batched owner-memory digest turn
-- returned. One row per distinct normalized text (memory_id is its sha256), so the same paragraph
-- arriving from two sources is stored once. The rows are injected, fenced as untrusted, into
-- admission, prompt decisions and conversations by keyword overlap.
CREATE TABLE IF NOT EXISTS supervisor_owner_memory (
    memory_id TEXT PRIMARY KEY CHECK(length(memory_id) = 64),
    kind TEXT NOT NULL CHECK(kind IN ('system','preference','person','fact')),
    text TEXT NOT NULL CHECK(length(text) BETWEEN 1 AND 2000),
    -- Where the row came from: 'omo-memory' (a mirrored agent-memory file), 'owner' (an owner
    -- message), 'digest' (a digest turn's answer), 'import' (a seeded session turn).
    source TEXT NOT NULL CHECK(length(source) BETWEEN 1 AND 64),
    -- The file path, source message id or digest id behind the row.
    source_ref TEXT NOT NULL CHECK(length(source_ref) BETWEEN 1 AND 512),
    project_id TEXT,
    -- Space-separated lowercase tokens (`reference_docs::keywords`).
    keywords TEXT NOT NULL,
    injected INTEGER NOT NULL DEFAULT 0 CHECK(injected >= 0),
    last_injected_at TEXT,
    created_at TEXT NOT NULL,
    seen_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_supervisor_owner_memory_source
    ON supervisor_owner_memory(source, source_ref);

-- Owner-memory engine turns (role owner_ingest) and owner-memory rows created that UTC day, so
-- the cost of learning and what it stored are measured per day.
ALTER TABLE supervisor_daily_measurements
    ADD COLUMN memory_model_calls INTEGER NOT NULL DEFAULT 0 CHECK(memory_model_calls >= 0);
ALTER TABLE supervisor_daily_measurements
    ADD COLUMN owner_memories_stored INTEGER NOT NULL DEFAULT 0 CHECK(owner_memories_stored >= 0);
