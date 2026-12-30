-- 10WH partial and covering indexes on agent_memory for supervisor-memory.sqlite:
-- - idx_agent_memory_pending: partial covering index for pending_rows() (avoids scanning offered rows and temp B-tree sort).
-- - idx_agent_memory_refused: partial index for retry_refused() (touches only refused/declined subset).
-- - idx_agent_memory_summary_cover: covering index for summary() (avoids reading multi-MB content pages).

CREATE INDEX IF NOT EXISTS idx_agent_memory_pending
    ON agent_memory(group_id, harness, identity_key, revision, kind, row_key)
    WHERE local_state = 'pending';

CREATE INDEX IF NOT EXISTS idx_agent_memory_refused
    ON agent_memory(group_id, harness, local_state, identity_key, revision)
    WHERE local_state IN ('refused', 'declined');

CREATE INDEX IF NOT EXISTS idx_agent_memory_summary_cover
    ON agent_memory(group_id, harness, identity_key, conflict, deleted, local_state);
