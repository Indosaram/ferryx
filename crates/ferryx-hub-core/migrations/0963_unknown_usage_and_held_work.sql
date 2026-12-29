-- An agent may report no usage for a turn: that run is kept with unknown (NULL) tokens, not zero.
-- A pane message is a run of its own, so its row names the goal and harness it counts against
-- itself. Such a row is kept for good: it is what refuses a late retry of its message.
CREATE TABLE supervisor_run_usage_new (
    run_id TEXT PRIMARY KEY,
    tokens INTEGER,
    goal_id TEXT,
    harness TEXT,
    updated_at TEXT NOT NULL
);
INSERT INTO supervisor_run_usage_new(run_id, tokens, updated_at)
    SELECT run_id, tokens, updated_at FROM supervisor_run_usage;
DROP TABLE supervisor_run_usage;
ALTER TABLE supervisor_run_usage_new RENAME TO supervisor_run_usage;

-- When the limit was set: setting it again is told of again.
ALTER TABLE supervisor_usage_limits ADD COLUMN set_at TEXT NOT NULL DEFAULT '';

-- Work a limit, a stop or a fence holds back ('held'), that one hub process is starting
-- ('starting'), or that reached its queue ('handed').
CREATE TABLE supervisor_held_work (
    request_id TEXT PRIMARY KEY,
    goal_id TEXT,
    harness TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('held','starting','handed')),
    claimed_by TEXT,
    held_at TEXT NOT NULL
);
