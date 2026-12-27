-- One store for everything the supervisor remembers. `supervisor_owner_memory` (0079),
-- `supervisor_lessons` (0028) and session notes (`memories`, 0003) become rows of
-- `supervisor_memory`, and the two lesson injection ledgers (0030, 0056) become one. Every row
-- keeps its id, text, counters and dates.
CREATE TABLE supervisor_memory (
    memory_id TEXT PRIMARY KEY NOT NULL,
    -- system, preference, person, fact: what the supervisor knows about its owner.
    -- lesson: a rule it derived from its own work. note: a session's scratch note.
    kind TEXT NOT NULL CHECK(kind IN ('system','preference','person','fact','lesson','note')),
    text TEXT NOT NULL,
    -- Who wrote the row, and the file, message, digest or piece of work behind it.
    source TEXT NOT NULL,
    source_ref TEXT NOT NULL,
    project_id TEXT,
    session_key TEXT,
    keywords TEXT NOT NULL DEFAULT '',
    metadata_json TEXT NOT NULL DEFAULT '{}',
    -- Lessons only.
    domain TEXT CHECK(domain IN ('goal','report')),
    rationale TEXT,
    state TEXT CHECK(state IN ('candidate','effective','ineffective','retired')),
    pinned INTEGER NOT NULL DEFAULT 0,
    helped INTEGER NOT NULL DEFAULT 0,
    hurt INTEGER NOT NULL DEFAULT 0,
    injected INTEGER NOT NULL DEFAULT 0,
    last_injected_at TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    CHECK((kind = 'lesson') = (domain IS NOT NULL AND rationale IS NOT NULL AND state IS NOT NULL)),
    CHECK((kind = 'note') = (session_key IS NOT NULL)),
    CHECK(kind <> 'lesson' OR (project_id IS NOT NULL AND length(text) <= 200))
);

INSERT INTO supervisor_memory(memory_id, kind, text, source, source_ref, project_id, keywords,
    injected, last_injected_at, created_at, updated_at)
SELECT memory_id, kind, text, source, source_ref, project_id, keywords,
    injected, last_injected_at, created_at, seen_at
FROM supervisor_owner_memory;

INSERT INTO supervisor_memory(memory_id, kind, text, source, source_ref, project_id, keywords,
    metadata_json, domain, rationale, state, pinned, helped, hurt, injected, last_injected_at,
    created_at, updated_at)
SELECT id, 'lesson', rule, 'reflection', evidence_ref, project, keywords,
    json_patch('{}', json_object('sourceGoal', source_goal, 'sourceRevision', source_revision)),
    domain, rationale, state, pinned, helped, hurt, injected, last_injected_at,
    created_at, updated_at
FROM supervisor_lessons;

INSERT INTO supervisor_memory(memory_id, kind, text, source, source_ref, session_key,
    metadata_json, created_at, updated_at)
SELECT id, 'note', content, 'session', session_key, session_key, metadata_json,
    created_at, updated_at
FROM memories;

CREATE INDEX idx_supervisor_memory_source ON supervisor_memory(source, source_ref);
CREATE INDEX idx_supervisor_memory_lessons
    ON supervisor_memory(domain, project_id, state) WHERE kind = 'lesson';
CREATE INDEX idx_supervisor_memory_notes
    ON supervisor_memory(session_key, updated_at) WHERE kind = 'note';

-- Which memories went into which piece of work (`goal:<goal_id>`, `report:<id>`,
-- `turn:<request_id>`) and how it went. A row is settled once.
CREATE TABLE supervisor_memory_injections (
    memory_id TEXT NOT NULL REFERENCES supervisor_memory(memory_id),
    subject_ref TEXT NOT NULL,
    injected_at TEXT NOT NULL,
    outcome TEXT CHECK(outcome IS NULL OR outcome IN ('helped','hurt','neutral')),
    settled_at TEXT,
    PRIMARY KEY(memory_id, subject_ref)
);
INSERT INTO supervisor_memory_injections(memory_id, subject_ref, injected_at, outcome, settled_at)
SELECT lesson_id, subject_ref, injected_at, outcome, settled_at FROM lesson_injections;
INSERT INTO supervisor_memory_injections(memory_id, subject_ref, injected_at, outcome, settled_at)
SELECT lesson_id, 'turn:' || turn_ref, injected_at, outcome, settled_at
FROM lesson_turn_injections;
CREATE INDEX idx_supervisor_memory_injections_open
    ON supervisor_memory_injections(subject_ref, settled_at);

DROP TABLE lesson_injections;
DROP TABLE lesson_turn_injections;
DROP TABLE supervisor_lessons;
DROP TABLE supervisor_owner_memory;
DROP TABLE memories;
