-- Secondary indexes for hub-ops inbox settlement and cron health / remediation hot paths.
-- All indexes are strictly additive, sargable on raw TEXT/INTEGER columns (no julianday()
-- expression indexes), and safe under PRAGMA foreign_keys = ON and 'now' timestamp inserts.

CREATE INDEX IF NOT EXISTS idx_inbox_decisions_status_class
    ON inbox_decisions(status, class, item_id);

CREATE INDEX IF NOT EXISTS idx_messages_role_created
    ON messages(role, created_at, session_key)
    WHERE role = 'user';

CREATE INDEX IF NOT EXISTS idx_owner_answer_obligations_adapter_thread
    ON owner_answer_obligations(adapter, thread_id, admitted_at)
    WHERE thread_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_cron_runs_running
    ON cron_runs(status, owner_pid, lease_until)
    WHERE status = 'running';

CREATE INDEX IF NOT EXISTS idx_cron_runs_job_started
    ON cron_runs(job_id, started_at DESC);

CREATE INDEX IF NOT EXISTS idx_cron_runs_job_finished
    ON cron_runs(job_id, status, finished_at DESC)
    WHERE finished_at IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_cron_runs_job_finished_desc
    ON cron_runs(job_id, finished_at DESC, status)
    WHERE finished_at IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_cron_runs_finished_status
    ON cron_runs(finished_at, status)
    WHERE finished_at IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_cron_incidents_job_status
    ON cron_incidents(job_id, status);

CREATE INDEX IF NOT EXISTS idx_cron_problems_job_status
    ON cron_problems(job_id, status);

CREATE INDEX IF NOT EXISTS idx_cron_problems_lane
    ON cron_problems(lane_key)
    WHERE lane_key IS NOT NULL;
