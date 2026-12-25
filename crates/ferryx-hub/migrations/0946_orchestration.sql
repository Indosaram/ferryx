-- One owner command split into child goals, plus the rules and usage that bound autonomous work.
-- A goal without a row in supervisor_goal_parts keeps working exactly as before.
CREATE TABLE supervisor_goal_parts (
    child_goal_id TEXT PRIMARY KEY REFERENCES supervisor_goals(goal_id) ON DELETE CASCADE,
    parent_goal_id TEXT NOT NULL REFERENCES supervisor_goals(goal_id) ON DELETE CASCADE,
    part_key TEXT NOT NULL,
    position INTEGER NOT NULL,
    write_scope TEXT NOT NULL DEFAULT '[]' CHECK(json_valid(write_scope)),
    role TEXT NOT NULL DEFAULT 'work' CHECK(role IN ('work','review')),
    CHECK(child_goal_id <> parent_goal_id),
    UNIQUE(parent_goal_id, part_key)
);
CREATE INDEX idx_supervisor_goal_parts_parent ON supervisor_goal_parts(parent_goal_id, position);

-- The FAP harness a goal runs on, and its thread at the fap-drivers host.
CREATE TABLE supervisor_goal_runs (
    run_id TEXT PRIMARY KEY,
    goal_id TEXT NOT NULL REFERENCES supervisor_goals(goal_id) ON DELETE CASCADE,
    attempt INTEGER NOT NULL,
    harness_id TEXT NOT NULL,
    account_id TEXT NOT NULL DEFAULT '',
    fap_thread TEXT,
    state TEXT NOT NULL CHECK(state IN ('queued','running','succeeded','failed','stopped')),
    failure TEXT,
    queued_reason TEXT,
    created_at TEXT NOT NULL,
    ended_at TEXT,
    UNIQUE(goal_id, attempt)
);
CREATE INDEX idx_supervisor_goal_runs_live
    ON supervisor_goal_runs(harness_id, account_id, state, created_at);

-- Concurrent runs per registered harness and account ('' is every account). No row: no limit.
CREATE TABLE supervisor_harness_limits (
    harness_id TEXT NOT NULL,
    account_id TEXT NOT NULL DEFAULT '',
    max_running INTEGER NOT NULL CHECK(max_running > 0),
    PRIMARY KEY(harness_id, account_id)
);

-- What the owner allowed in advance, per project ('' is every project). No row: ask.
CREATE TABLE supervisor_autonomy_rules (
    project_id TEXT NOT NULL DEFAULT '',
    action TEXT NOT NULL CHECK(action IN ('push_branch','open_pr','merge','deploy','delete','spend')),
    decision TEXT NOT NULL CHECK(decision IN ('allow','ask','deny')),
    updated_at TEXT NOT NULL,
    PRIMARY KEY(project_id, action)
);

CREATE TABLE supervisor_usage_limits (
    scope TEXT PRIMARY KEY CHECK(scope IN ('goal','day')),
    max_tokens INTEGER NOT NULL CHECK(max_tokens > 0)
);
CREATE TABLE supervisor_run_usage (
    run_id TEXT PRIMARY KEY REFERENCES supervisor_goal_runs(run_id) ON DELETE CASCADE,
    tokens INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL
);
-- One row while the owner's "stop everything" is in force.
CREATE TABLE supervisor_stop (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    stopped_at TEXT NOT NULL
);
