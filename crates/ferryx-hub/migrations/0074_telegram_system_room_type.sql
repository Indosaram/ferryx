-- Telegram joins the owner chat adapters, and hub-originated work (a cron verifier, an
-- autonomous follow-up) is admitted under the adapter 'system'. 'system' is never a channel a
-- binding or a clarification lives in, so only supervisor_requests and
-- supervisor_memory_sources accept it; every adapter CHECK accepts 'telegram'. inbox_items
-- accepts 'telegram' items and records a KakaoTalk room's type, kakao_room_reads keeps the read
-- state PirateTalk reports per room, and cron_runs records what started a run ('scheduled',
-- 'run-now' or 'verifier:<goal_id>').
--
-- The rebuilt tables keep every row, rowid, index, trigger and foreign key. inbox_decisions
-- references inbox_items and supervisor_requests references supervisor_channel_bindings, and
-- the hub opens SQLite with foreign keys on, so the checks are deferred to COMMIT. A parent
-- table is not rebuilt as create-_next/drop/rename: the drop leaves deferred violations that a
-- rename never clears. Its rows go to a scratch table, the table is dropped and created again
-- under its own name, and the rows go back, which satisfies the children again before COMMIT.
PRAGMA defer_foreign_keys = ON;

-- Rebuilding by copy rewrites a table's sqlite_sequence entry from the rows copied; saving the
-- entries and putting them back leaves the sequence exactly as it was (0073 does the same).
CREATE TABLE _telegram_system_sequence (name TEXT PRIMARY KEY, seq INTEGER);
INSERT INTO _telegram_system_sequence
SELECT name, seq FROM sqlite_sequence
 WHERE name IN ('inbox_items', 'supervisor_channel_bindings', 'supervisor_requests',
                'supervisor_memory_sources', 'supervisor_questions');

-- inbox_items (parent of inbox_decisions): scratch-table order.
CREATE TABLE _inbox_items_scratch AS SELECT rowid AS scratch_rowid, * FROM inbox_items;
DROP TABLE inbox_items;
CREATE TABLE inbox_items (
    id TEXT PRIMARY KEY,
    source TEXT NOT NULL CHECK(source IN ('mail','kakao','discord','imessage','cron','slack','github','telegram')),
    source_ref TEXT NOT NULL,
    thread_ref TEXT,
    author TEXT,
    title TEXT,
    snippet TEXT NOT NULL,
    received_at TEXT NOT NULL,
    link TEXT,
    raw_hash TEXT NOT NULL,
    collected_at TEXT NOT NULL,
    room_type TEXT,
    UNIQUE(source, source_ref)
);
INSERT INTO inbox_items
    (rowid, id, source, source_ref, thread_ref, author, title, snippet, received_at, link,
     raw_hash, collected_at)
SELECT scratch_rowid, id, source, source_ref, thread_ref, author, title, snippet, received_at,
     link, raw_hash, collected_at
FROM _inbox_items_scratch ORDER BY scratch_rowid;
DROP TABLE _inbox_items_scratch;
-- Created at hub start by lanes::kibitzer::ensure_schema; a dropped table takes its triggers
-- with it, so the trigger is put back here rather than left missing until the next start.
CREATE TRIGGER IF NOT EXISTS kibitzer_inbox_insert AFTER INSERT ON inbox_items
         BEGIN UPDATE kibitzer_state SET generation = generation + 1; END;

-- supervisor_channel_bindings (parent of supervisor_requests): scratch-table order.
CREATE TABLE _supervisor_channel_bindings_scratch AS
SELECT rowid AS scratch_rowid, * FROM supervisor_channel_bindings;
DROP TABLE supervisor_channel_bindings;
CREATE TABLE supervisor_channel_bindings (
    binding_id TEXT PRIMARY KEY CHECK(length(binding_id) = 36),
    supervisor_id TEXT NOT NULL,
    provider TEXT NOT NULL CHECK(provider IN ('slack','discord','desktop','phone','cli','mcp','telegram')),
    workspace_id TEXT NOT NULL DEFAULT '',
    account_id TEXT NOT NULL DEFAULT '',
    channel_id TEXT NOT NULL CHECK(length(channel_id) BETWEEN 1 AND 256),
    thread_id TEXT NOT NULL DEFAULT '',
    owner_principal TEXT NOT NULL CHECK(length(owner_principal) BETWEEN 1 AND 256),
    project_id TEXT,
    goal_id TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE(provider, workspace_id, account_id, channel_id, thread_id, owner_principal),
    FOREIGN KEY(supervisor_id, owner_principal)
        REFERENCES supervisor_identity(supervisor_id, owner_principal),
    FOREIGN KEY(supervisor_id, project_id) REFERENCES supervisor_projects(supervisor_id, project_id),
    FOREIGN KEY(supervisor_id, goal_id) REFERENCES supervisor_goals(supervisor_id, goal_id)
);
INSERT INTO supervisor_channel_bindings
    (rowid, binding_id, supervisor_id, provider, workspace_id, account_id, channel_id,
     thread_id, owner_principal, project_id, goal_id, created_at, updated_at)
SELECT scratch_rowid, binding_id, supervisor_id, provider, workspace_id, account_id,
     channel_id, thread_id, owner_principal, project_id, goal_id, created_at, updated_at
FROM _supervisor_channel_bindings_scratch ORDER BY scratch_rowid;
DROP TABLE _supervisor_channel_bindings_scratch;

-- supervisor_requests: nothing references it, so the 0073 order is safe.
CREATE TABLE supervisor_requests_next (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    source_adapter TEXT NOT NULL CHECK(source_adapter IN ('slack','discord','desktop','phone','cli','mcp','telegram','system')),
    source_message_id TEXT NOT NULL CHECK(length(source_message_id) BETWEEN 1 AND 512),
    body TEXT NOT NULL CHECK(length(body) >= 1),
    body_sha256 TEXT NOT NULL CHECK(length(body_sha256) = 64),
    supervisor_id TEXT NOT NULL,
    goal_id TEXT NOT NULL,
    owner_principal TEXT NOT NULL,
    channel_binding_id TEXT REFERENCES supervisor_channel_bindings(binding_id),
    admitted_revision INTEGER NOT NULL CHECK(admitted_revision >= 1),
    created_at TEXT NOT NULL,
    UNIQUE(source_adapter, source_message_id),
    FOREIGN KEY(supervisor_id, owner_principal)
        REFERENCES supervisor_identity(supervisor_id, owner_principal),
    FOREIGN KEY(supervisor_id, goal_id) REFERENCES supervisor_goals(supervisor_id, goal_id)
);
INSERT INTO supervisor_requests_next
    (id, source_adapter, source_message_id, body, body_sha256, supervisor_id, goal_id,
     owner_principal, channel_binding_id, admitted_revision, created_at)
SELECT id, source_adapter, source_message_id, body, body_sha256, supervisor_id, goal_id,
     owner_principal, channel_binding_id, admitted_revision, created_at
FROM supervisor_requests ORDER BY id;
DROP TABLE supervisor_requests;
ALTER TABLE supervisor_requests_next RENAME TO supervisor_requests;
CREATE INDEX IF NOT EXISTS idx_supervisor_requests_goal ON supervisor_requests(goal_id, id);
CREATE UNIQUE INDEX IF NOT EXISTS uq_supervisor_requests_one_adoption
    ON supervisor_requests(source_message_id)
    WHERE source_message_id LIKE 'adopt:%' OR source_message_id LIKE 'adopt-session:%';

-- supervisor_memory_sources: nothing references it, so the 0073 order is safe.
CREATE TABLE supervisor_memory_sources_next (
    source_id TEXT PRIMARY KEY CHECK(length(source_id) BETWEEN 1 AND 512),
    supervisor_id TEXT NOT NULL REFERENCES supervisor_identity(supervisor_id),
    owner_principal TEXT NOT NULL,
    source_adapter TEXT NOT NULL CHECK(source_adapter IN ('slack','discord','desktop','phone','cli','mcp','import','telegram','system')),
    source_message_id TEXT NOT NULL,
    action TEXT NOT NULL CHECK(action IN ('teach','correct','forget','ingest')),
    project_id TEXT REFERENCES supervisor_projects(project_id),
    body TEXT NOT NULL,
    body_sha256 TEXT NOT NULL CHECK(length(body_sha256) = 64),
    target_receipt_id TEXT,
    receipt_id TEXT,
    state TEXT NOT NULL,
    last_error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    CHECK((action IN ('correct','forget')) = (target_receipt_id IS NOT NULL))
);
INSERT INTO supervisor_memory_sources_next
    (rowid, source_id, supervisor_id, owner_principal, source_adapter, source_message_id,
     action, project_id, body, body_sha256, target_receipt_id, receipt_id, state, last_error,
     created_at, updated_at)
SELECT rowid, source_id, supervisor_id, owner_principal, source_adapter, source_message_id,
     action, project_id, body, body_sha256, target_receipt_id, receipt_id, state, last_error,
     created_at, updated_at
FROM supervisor_memory_sources ORDER BY rowid;
DROP TABLE supervisor_memory_sources;
ALTER TABLE supervisor_memory_sources_next RENAME TO supervisor_memory_sources;
CREATE INDEX IF NOT EXISTS idx_supervisor_memory_sources_receipt
    ON supervisor_memory_sources(receipt_id) WHERE receipt_id IS NOT NULL;

-- supervisor_questions: nothing references it, so the 0073 order is safe.
CREATE TABLE supervisor_questions_next (
    question_id TEXT PRIMARY KEY CHECK(length(question_id) = 36),
    supervisor_id TEXT NOT NULL REFERENCES supervisor_identity(supervisor_id),
    owner_principal TEXT NOT NULL CHECK(length(owner_principal) BETWEEN 1 AND 256),
    adapter TEXT NOT NULL CHECK(adapter IN ('slack','discord','desktop','phone','cli','mcp','telegram')),
    conversation_id TEXT NOT NULL CHECK(length(conversation_id) BETWEEN 1 AND 512),
    channel_id TEXT NOT NULL DEFAULT '' CHECK(length(channel_id) <= 256),
    thread_id TEXT NOT NULL DEFAULT '' CHECK(length(thread_id) <= 256),
    question_message_ts TEXT,
    missing TEXT NOT NULL CHECK(missing IN ('project','host')),
    options_json TEXT NOT NULL CHECK(json_valid(options_json) AND json_type(options_json) = 'array'),
    draft_json TEXT NOT NULL CHECK(json_valid(draft_json) AND json_type(draft_json) = 'object'),
    recommended_index INTEGER CHECK(recommended_index IS NULL OR recommended_index >= 1),
    status TEXT NOT NULL DEFAULT 'open' CHECK(status IN ('open','answered','superseded')),
    created_at TEXT NOT NULL,
    answered_at TEXT,
    FOREIGN KEY(supervisor_id, owner_principal)
        REFERENCES supervisor_identity(supervisor_id, owner_principal)
);
INSERT INTO supervisor_questions_next
    (rowid, question_id, supervisor_id, owner_principal, adapter, conversation_id, channel_id,
     thread_id, question_message_ts, missing, options_json, draft_json, recommended_index,
     status, created_at, answered_at)
SELECT rowid, question_id, supervisor_id, owner_principal, adapter, conversation_id,
     channel_id, thread_id, question_message_ts, missing, options_json, draft_json,
     recommended_index, status, created_at, answered_at
FROM supervisor_questions ORDER BY rowid;
DROP TABLE supervisor_questions;
ALTER TABLE supervisor_questions_next RENAME TO supervisor_questions;
CREATE INDEX IF NOT EXISTS idx_supervisor_questions_open
    ON supervisor_questions(owner_principal, adapter, conversation_id, status, created_at);

DELETE FROM sqlite_sequence
 WHERE name IN ('inbox_items', 'supervisor_channel_bindings', 'supervisor_requests',
                'supervisor_memory_sources', 'supervisor_questions');
INSERT INTO sqlite_sequence (name, seq)
SELECT name, seq FROM _telegram_system_sequence;
DROP TABLE _telegram_system_sequence;

-- Read state of one KakaoTalk room as PirateTalk reports it: the last read log id or an unread
-- count, whichever it returns.
CREATE TABLE IF NOT EXISTS kakao_room_reads (
    room_id TEXT PRIMARY KEY,
    last_read_log_id TEXT,
    unread_count INTEGER,
    updated_at TEXT NOT NULL
);

ALTER TABLE cron_runs ADD COLUMN started_by TEXT;
