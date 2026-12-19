-- Every scheduled job belongs to one machine: the account machine id (the supervisor lease's
-- machine id) whose daemon runs it, on every lease role. NULL is a row written before pinning
-- existed (or by a writer that knows no machine id); only the machine whose database is
-- authoritative (the lease holder, or an install without a lease) runs such a row, and it pins
-- the row to itself the first time it does. See `cron_pin`.
ALTER TABLE scheduled_jobs ADD COLUMN machine_id TEXT;

CREATE INDEX IF NOT EXISTS idx_scheduled_jobs_machine
    ON scheduled_jobs(machine_id, enabled, next_run_at);
