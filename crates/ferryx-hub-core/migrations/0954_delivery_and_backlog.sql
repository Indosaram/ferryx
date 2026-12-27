-- Per-project delivery mode, commit-bound delivery state, owner backlog, and backlog settings.

-- Delivery mode per project ('' is every project). No row: local.
CREATE TABLE supervisor_delivery_modes (
    project_id TEXT PRIMARY KEY,
    mode TEXT NOT NULL CHECK(mode IN ('local','local_push','pr')),
    updated_at TEXT NOT NULL
);

-- One delivery record per completed reviewable goal.
CREATE TABLE supervisor_deliveries (
    goal_id TEXT PRIMARY KEY REFERENCES supervisor_goals(goal_id) ON DELETE CASCADE,
    mode TEXT NOT NULL CHECK(mode IN ('local','local_push','pr')),
    state TEXT NOT NULL CHECK(state IN (
        'pending',
        'asking',
        'syncing',
        'checking',
        'reviewing',
        'landing',
        'waiting_ci',
        'repairing',
        'needs_owner',
        'delivered',
        'declined'
    )),
    head TEXT,
    checked_head TEXT,
    target TEXT,
    merged_commit TEXT,
    pr_url TEXT,
    approval TEXT CHECK(approval IN ('open','merge')),
    repairs INTEGER NOT NULL DEFAULT 0,
    review_round INTEGER NOT NULL DEFAULT 1,
    moved_count INTEGER NOT NULL DEFAULT 0,
    transient_errors INTEGER NOT NULL DEFAULT 0,
    next_retry_at TEXT,
    last_pushed_at TEXT,
    ci_wait_started_at TEXT,
    repair_body TEXT,
    repair_goal_id TEXT,
    -- The tree's HEAD before a sync whose merges are not yet recorded, and the merge commits
    -- (space separated) in which Ferryx brought the target into the branch.
    sync_from TEXT,
    hub_merges TEXT NOT NULL DEFAULT '',
    -- The diff ('<merge base> <head>') a review was last asked for, and the one it last passed.
    review_asked TEXT,
    review_passed TEXT,
    reason_code TEXT,
    reason TEXT,
    -- The end ('<state>:<review_round>') the owner was last told about.
    reported TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX idx_supervisor_deliveries_open
    ON supervisor_deliveries(state, created_at);

-- Owner-queued backlog items, started automatically in priority order when there is room.
CREATE TABLE supervisor_backlog (
    item_id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL DEFAULT '',
    title TEXT NOT NULL,
    work TEXT NOT NULL CHECK(json_valid(work)),
    priority INTEGER NOT NULL DEFAULT 2 CHECK(priority BETWEEN 0 AND 3),
    state TEXT NOT NULL CHECK(state IN ('queued','started','question','done','cancelled')),
    attempts INTEGER NOT NULL DEFAULT 0,
    start_no INTEGER NOT NULL DEFAULT 0,
    goal_id TEXT,
    reason TEXT,
    source_message_id TEXT UNIQUE,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX idx_supervisor_backlog_next
    ON supervisor_backlog(state, priority, created_at, item_id);

-- Singleton backlog starter settings.
CREATE TABLE supervisor_backlog_settings (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    max_open INTEGER NOT NULL DEFAULT 2 CHECK(max_open > 0),
    paused INTEGER NOT NULL DEFAULT 0 CHECK(paused IN (0, 1))
);
