-- Every scheduled job belongs to one machine: the account machine id (the supervisor lease's
-- machine id) whose daemon runs it, on every lease role. NULL is a row from before pinning;
-- the daemon pins such rows to the machine they came from when it opens the database. See
-- `cron_pin`.
ALTER TABLE scheduled_jobs ADD COLUMN machine_id TEXT;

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

-- Jobs a machine deleted: an import of the holder's copy must not bring them back.
CREATE TABLE IF NOT EXISTS cron_job_tombstones (
    job_id TEXT PRIMARY KEY NOT NULL,
    machine_id TEXT,
    deleted_at TEXT NOT NULL
);
