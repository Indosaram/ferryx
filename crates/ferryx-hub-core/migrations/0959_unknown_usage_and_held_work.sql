-- An agent may report no usage for a turn: that run is kept with unknown (NULL) tokens, not zero.
-- A pane message is a run of its own, so its row names the goal it counts against itself.
CREATE TABLE supervisor_run_usage_new (
    run_id TEXT PRIMARY KEY,
    tokens INTEGER,
    goal_id TEXT,
    updated_at TEXT NOT NULL
);
INSERT INTO supervisor_run_usage_new(run_id, tokens, updated_at)
    SELECT run_id, tokens, updated_at FROM supervisor_run_usage;
DROP TABLE supervisor_run_usage;
ALTER TABLE supervisor_run_usage_new RENAME TO supervisor_run_usage;

-- Internal work a limit, a stop or a fence holds back, until it may start.
CREATE TABLE supervisor_held_work (
    request_id TEXT PRIMARY KEY,
    goal_id TEXT,
    harness TEXT NOT NULL,
    held_at TEXT NOT NULL
);
