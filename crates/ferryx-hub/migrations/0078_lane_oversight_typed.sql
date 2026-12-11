-- Typed oversight (supervisor parity T3): the Cataly stuck rule and typed usage.
-- A lane is stuck when its agent has been busy (typed `working`) for 20 minutes, no new evidence
-- arrived for 20 minutes and its worktree fingerprint has not changed for 20 minutes; the lead
-- hears it once per quiet stretch. The fingerprint is the last one the hub read and when it last
-- changed; NULL is unknown, which never yields a stuck verdict.
ALTER TABLE lane_oversight ADD COLUMN stuck_alerted INTEGER NOT NULL DEFAULT 0;
ALTER TABLE lane_oversight ADD COLUMN fingerprint TEXT;
ALTER TABLE lane_oversight ADD COLUMN fingerprint_at_ms INTEGER;

-- A typed usage source (an agent transcript's own usage records, an mhc RPC usage event) reports
-- a cumulative figure: one row per run and source, replaced by each newer reading. Rows without
-- a source stay one record each.
ALTER TABLE lane_usage ADD COLUMN source TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS idx_lane_usage_source
    ON lane_usage(lane_key, run, source) WHERE source IS NOT NULL;
