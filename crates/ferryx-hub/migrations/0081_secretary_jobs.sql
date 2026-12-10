-- Owner watches, reminders, scheduled owner jobs and calendar proposals (supervisor track T6).
-- Number 0081: the next free number after 0074 plus the T6 track offset; renumber at integration
-- if needed. Additive only.
--
-- One row per owner job. `origin_*` is where the owner asked (the conversation every delivery
-- goes back to), captured from the authenticated actor of the turn, never from model arguments.
-- `next_at` (RFC 3339 UTC) is the next time the daemon timer looks at the row: the due time of a
-- reminder or scheduled occurrence, the next poll of a watch, the expiry of a proposal.
CREATE TABLE IF NOT EXISTS secretary_jobs (
    job_id TEXT PRIMARY KEY CHECK(length(job_id) BETWEEN 1 AND 64),
    kind TEXT NOT NULL CHECK(kind IN ('remind','watch','schedule','calendar_proposal')),
    owner_principal TEXT NOT NULL CHECK(length(owner_principal) BETWEEN 1 AND 256),
    origin_adapter TEXT NOT NULL CHECK(length(origin_adapter) BETWEEN 1 AND 32),
    origin_message_id TEXT NOT NULL CHECK(length(origin_message_id) BETWEEN 1 AND 512),
    origin_binding_id TEXT,
    title TEXT NOT NULL CHECK(length(title) BETWEEN 1 AND 300),
    spec_json TEXT NOT NULL CHECK(json_valid(spec_json)),
    state TEXT NOT NULL CHECK(state IN ('active','done','cancelled','expired','failed',
        'pending_approval','approved','declined')),
    next_at TEXT,
    fired_count INTEGER NOT NULL DEFAULT 0 CHECK(fired_count >= 0),
    last_fired_at TEXT,
    last_note TEXT,
    -- A watch's last observation (baseline of a file watch, events already announced by a
    -- calendar watch); opaque to everything but the watch evaluator.
    watch_state TEXT,
    consecutive_errors INTEGER NOT NULL DEFAULT 0 CHECK(consecutive_errors >= 0),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_secretary_jobs_due ON secretary_jobs(state, next_at);
CREATE INDEX IF NOT EXISTS idx_secretary_jobs_owner ON secretary_jobs(owner_principal, state);

-- One row per occurrence the timer handled, claimed before its delivery is queued in the same
-- write: a restart or a second timer never handles the same occurrence twice.
CREATE TABLE IF NOT EXISTS secretary_occurrences (
    job_id TEXT NOT NULL,
    due_at TEXT NOT NULL,
    outcome TEXT NOT NULL CHECK(outcome IN ('delivered','skipped_late','admitted','failed','expired')),
    note TEXT,
    recorded_at TEXT NOT NULL,
    PRIMARY KEY(job_id, due_at)
);

-- Secretary settings and timer bookkeeping (brief settings, the owner's last seen activity).
CREATE TABLE IF NOT EXISTS secretary_state (
    key TEXT PRIMARY KEY CHECK(length(key) BETWEEN 1 AND 128),
    value TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
