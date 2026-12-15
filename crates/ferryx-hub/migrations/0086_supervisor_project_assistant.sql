-- Supervisor project assistant. Additive: three new tables; every existing table, index and
-- trigger is unchanged.
--
-- supervisor_project_record is the hub-owned record of one project: dated, sourced judgments
-- and decisions (never live git/PR/CI/session facts, which are re-read every wake). An entry is
-- never deleted and its text is never rewritten: it is closed (done, declined) or superseded by
-- a newer entry, so what the supervisor once believed stays visible with its date and source.
CREATE TABLE IF NOT EXISTS supervisor_project_record (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id TEXT NOT NULL REFERENCES supervisor_projects(project_id),
    kind TEXT NOT NULL CHECK(kind IN ('goal','decision','blocker','risk','note')),
    text TEXT NOT NULL CHECK(length(text) BETWEEN 1 AND 2000),
    -- 'owner' only from an owner-authored turn; 'observed' from live facts; 'inferred' from the
    -- supervisor's own judgment.
    source TEXT NOT NULL CHECK(source IN ('owner','observed','inferred')),
    evidence_json TEXT NOT NULL DEFAULT '[]'
        CHECK(json_valid(evidence_json) AND json_type(evidence_json) = 'array'),
    -- The first evidence ref, normalized (session:<host>/<id>, goal:<id>, pr:<repo>#<n>,
    -- branch:<project>/<name>), so a reworded finding on the same evidence is recognized.
    evidence_key TEXT CHECK(evidence_key IS NULL OR length(evidence_key) BETWEEN 1 AND 512),
    observed_at TEXT NOT NULL,
    follow_up_at TEXT,
    closed_at TEXT,
    close_reason TEXT CHECK(close_reason IS NULL OR close_reason IN ('done','declined','superseded')),
    superseded_by INTEGER REFERENCES supervisor_project_record(id),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    CHECK((closed_at IS NULL) = (close_reason IS NULL)),
    CHECK(superseded_by IS NULL OR close_reason = 'superseded')
);
CREATE INDEX IF NOT EXISTS idx_supervisor_project_record_open
    ON supervisor_project_record(project_id, closed_at);
CREATE INDEX IF NOT EXISTS idx_supervisor_project_record_follow_up
    ON supervisor_project_record(follow_up_at);

-- One model wake of the project assistant: why it ran (a digest change, a due follow-up, or the
-- slow recheck), the digest it saw, and how it ended. A failed wake carries the time before which
-- the project is not woken again.
CREATE TABLE IF NOT EXISTS supervisor_assistant_wakes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id TEXT NOT NULL REFERENCES supervisor_projects(project_id),
    digest_hash TEXT NOT NULL CHECK(length(digest_hash) BETWEEN 1 AND 128),
    digest_text TEXT NOT NULL CHECK(length(digest_text) <= 8000),
    cause TEXT NOT NULL CHECK(cause IN ('change','follow_up','recheck')),
    started_at TEXT NOT NULL,
    finished_at TEXT,
    outcome TEXT CHECK(outcome IS NULL OR outcome IN ('silent','interrupt','brief','failed')),
    reply_hash TEXT CHECK(reply_hash IS NULL OR length(reply_hash) BETWEEN 1 AND 128),
    next_retry_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_supervisor_assistant_wakes_project
    ON supervisor_assistant_wakes(project_id, started_at);

-- A finding held for the next brief window instead of interrupting the owner. delivered_at is
-- set once, when a brief carried it.
CREATE TABLE IF NOT EXISTS supervisor_assistant_brief_items (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id TEXT NOT NULL REFERENCES supervisor_projects(project_id),
    record_id INTEGER REFERENCES supervisor_project_record(id),
    kind TEXT NOT NULL CHECK(length(kind) BETWEEN 1 AND 32),
    text TEXT NOT NULL CHECK(length(text) BETWEEN 1 AND 2000),
    created_at TEXT NOT NULL,
    delivered_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_supervisor_assistant_brief_items_pending
    ON supervisor_assistant_brief_items(delivered_at, project_id);
