-- The supervisor tools of long-lived pane sessions (plan todo 8). New tables only: no existing
-- row changes.

-- One tool credential per pane session. Only its SHA-256 is kept; the value lives in a private
-- file the pane reads. `pane` is the session's own pane, whose prompts its supervisor never answers.
CREATE TABLE supervisor_pane_credentials (
    session TEXT PRIMARY KEY,
    credential_sha256 BLOB NOT NULL UNIQUE,
    pane TEXT,
    rotated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);

-- The turn each accepted message of a pane session opened, by the message's request id. A row
-- left open by a hub that ended is closed as 'unknown' by the next start.
CREATE TABLE supervisor_pane_turns (
    request_id TEXT PRIMARY KEY,
    session TEXT NOT NULL,
    requester_kind TEXT NOT NULL CHECK (requester_kind IN ('person', 'webhook')),
    requester TEXT NOT NULL,
    opened_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    closed_at TEXT,
    closed_by TEXT CHECK (closed_by IN ('completed', 'failed', 'stopped', 'pane_exited',
        'agent_exited', 'lease_lost', 'unknown')),
    CHECK ((closed_at IS NULL) = (closed_by IS NULL))
);
CREATE UNIQUE INDEX supervisor_pane_turns_one_open
    ON supervisor_pane_turns (session) WHERE closed_at IS NULL;

-- The work a pane session's turn submitted, with the message and the person it came from.
CREATE TABLE supervisor_pane_work (
    goal_id TEXT PRIMARY KEY,
    session TEXT NOT NULL,
    request_id TEXT NOT NULL,
    requester_kind TEXT NOT NULL CHECK (requester_kind IN ('person', 'webhook')),
    requester TEXT NOT NULL,
    recorded_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);
CREATE INDEX supervisor_pane_work_session ON supervisor_pane_work (session);
