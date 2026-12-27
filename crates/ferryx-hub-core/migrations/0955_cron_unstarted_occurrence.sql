-- The due occurrence (the job's cleared next_run_at) of a scheduled claim whose job has not started.
-- Cleared before the job executes, so a running row that still has it did nothing and its
-- occurrence can be given back. NULL for run-now runs and for claims of older builds.
ALTER TABLE cron_runs ADD COLUMN unstarted_occurrence TEXT;
