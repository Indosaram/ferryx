-- 10WH Wave 4: low-risk runtime indexes for hub supervisor hot paths.
-- Uses 0962 to avoid conflicting with PR #89 (0960) and PR #119 (0961).

-- Win #1: fast lookup by source_message_id (and covering source_adapter) for supervisor_requests.
CREATE INDEX IF NOT EXISTS idx_supervisor_requests_msg_id
    ON supervisor_requests(source_message_id, source_adapter);

-- Win #2: partial indexes for open questions and draft_json asked_by lookups.
CREATE INDEX IF NOT EXISTS idx_supervisor_questions_open_status
    ON supervisor_questions(status, created_at)
    WHERE status = 'open';
CREATE INDEX IF NOT EXISTS idx_supervisor_questions_asked_by
    ON supervisor_questions(json_extract(draft_json, '$.asked_by'))
    WHERE json_extract(draft_json, '$.asked_by') IS NOT NULL;

-- Win #3: partial indexes for live (running / queued) goal runs.
CREATE INDEX IF NOT EXISTS idx_supervisor_goal_runs_running
    ON supervisor_goal_runs(goal_id, created_at)
    WHERE state = 'running';
CREATE INDEX IF NOT EXISTS idx_supervisor_goal_runs_queued
    ON supervisor_goal_runs(goal_id, created_at)
    WHERE state = 'queued';

-- Win #4: partial index for supervisor memory ingest queue scans ordered by created_at, rowid.
CREATE INDEX IF NOT EXISTS idx_supervisor_memory_sources_ingest_state
    ON supervisor_memory_sources(action, state, created_at)
    WHERE action = 'ingest';
