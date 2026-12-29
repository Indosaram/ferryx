-- The supervisor's pane sessions (plan todo 12). New table only: no existing row changes.
--
-- One row per session the hub keeps in a pane: the owner's default session, an extra owner
-- session he asked for, one per shared channel and one per other admitted person. `kind` is set at
-- creation and never changes; it decides memory, vault and grants. `pane` is the daemon session the
-- agent runs in now and `conversation` the provider conversation it continues. `launch_request` is
-- the daemon spawn request id of a launch under way: a hub that dies in the middle of it repeats the
-- spawn with the same id, and the daemon answers with the pane it already made.
-- A session the owner stopped stays 'stopped', its pane closed, until he starts it again or sends
-- it a message; nothing restarts it by itself.
CREATE TABLE supervisor_pane_sessions (
    session TEXT PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('owner', 'channel', 'person', 'webhook')),
    -- The shared channel or person a channel or person session serves; NULL for an owner session.
    address TEXT,
    title TEXT NOT NULL,
    agent TEXT NOT NULL,
    model TEXT,
    effort TEXT,
    -- What the owner picked last; applied when the session is idle.
    wanted_agent TEXT NOT NULL,
    wanted_model TEXT,
    wanted_effort TEXT,
    cwd TEXT NOT NULL,
    pane TEXT,
    conversation TEXT,
    launch_request TEXT,
    -- The id of the pane's command guard, renewed by the next hub start.
    guard TEXT,
    state TEXT NOT NULL DEFAULT 'idle'
        CHECK (state IN ('idle', 'starting', 'live', 'failing', 'refused', 'stopped',
            'retired')),
    failures INTEGER NOT NULL DEFAULT 0,
    retry_at TEXT,
    last_error TEXT,
    -- When the owner was told this session keeps failing; cleared by the next good start.
    told_at TEXT,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);
CREATE UNIQUE INDEX supervisor_pane_sessions_address
    ON supervisor_pane_sessions (address) WHERE address IS NOT NULL AND state != 'retired';
