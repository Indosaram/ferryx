-- Every scheduled job belongs to one machine: the account machine id (the supervisor lease's
-- machine id) whose daemon runs it, on every lease role. NULL is a row from before pinning; no
-- enrolled machine runs it until the lease settles its pin. See `cron_pin`.
ALTER TABLE scheduled_jobs ADD COLUMN machine_id TEXT;

-- When the job's definition (schedule, payload, enabled, pin) was last written by the owner.
-- `updated_at` also moves on every run, so it cannot order definitions across machines.
ALTER TABLE scheduled_jobs ADD COLUMN defined_at TEXT;

-- When the owner last set `enabled` (create, pause, resume, an edit that names it). The
-- scheduler also turns jobs off (circuit breaker, retirement, repeat limit): that is run state
-- of the job's machine, and a merged definition carries `enabled` only when the owner set it
-- after the receiving copy did.
ALTER TABLE scheduled_jobs ADD COLUMN enabled_at TEXT;

CREATE INDEX IF NOT EXISTS idx_scheduled_jobs_machine
    ON scheduled_jobs(machine_id, enabled, next_run_at);

-- Occurrences of a job its machine did not run on time (the machine was offline or its
-- scheduler was not running). They are recorded here, never moved to another machine; the
-- machine runs the latest one once when it is back.
CREATE TABLE IF NOT EXISTS cron_missed (
    id TEXT PRIMARY KEY NOT NULL,
    job_id TEXT NOT NULL,
    machine_id TEXT,
    first_missed_at TEXT NOT NULL,
    last_missed_at TEXT NOT NULL,
    missed INTEGER NOT NULL,
    recorded_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_cron_missed_job ON cron_missed(job_id, recorded_at);

-- Deleted jobs: a merge of another machine's copy must not bring back a job deleted after
-- that copy was defined.
CREATE TABLE IF NOT EXISTS cron_job_tombstones (
    job_id TEXT PRIMARY KEY NOT NULL,
    machine_id TEXT,
    deleted_at TEXT NOT NULL
);
