-- The supervisor's verdict on a goal's settled run, given in its own pane session through the
-- `supervisor_goal_verdict` tool. `attempt` is the request id of the settled dispatch it judges:
-- one verdict per attempt, so a repeated or late call is refused, never applied twice. New table
-- only: no existing row changes.
CREATE TABLE supervisor_goal_verdicts (
    goal_id TEXT NOT NULL,
    attempt TEXT NOT NULL,
    goal_revision INTEGER NOT NULL,
    verdict TEXT NOT NULL CHECK (verdict IN ('complete', 'rework')),
    reason TEXT NOT NULL,
    operations_json TEXT NOT NULL DEFAULT '[]',
    recorded_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    PRIMARY KEY (goal_id, attempt)
);
