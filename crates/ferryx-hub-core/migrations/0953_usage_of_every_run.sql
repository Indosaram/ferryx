-- Chat, supervisor and scheduled runs use tokens too but have no goal run, so the reference to
-- supervisor_goal_runs refused their usage and the daily limit never counted them.
CREATE TABLE supervisor_run_usage_new (
    run_id TEXT PRIMARY KEY,
    tokens INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL
);
INSERT INTO supervisor_run_usage_new(run_id, tokens, updated_at)
    SELECT run_id, tokens, updated_at FROM supervisor_run_usage;
DROP TABLE supervisor_run_usage;
ALTER TABLE supervisor_run_usage_new RENAME TO supervisor_run_usage;
