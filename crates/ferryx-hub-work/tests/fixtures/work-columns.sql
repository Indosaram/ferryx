-- Columns the store needs beyond the cut-over migration.
ALTER TABLE supervisor_goals ADD COLUMN refusals INTEGER NOT NULL DEFAULT 0 CHECK(refusals >= 0);
ALTER TABLE supervisor_goals ADD COLUMN retry_not_before_ms INTEGER;
ALTER TABLE supervisor_goals ADD COLUMN setup_retries INTEGER NOT NULL DEFAULT 0 CHECK(setup_retries >= 0);
ALTER TABLE supervisor_goals ADD COLUMN evidence_id TEXT;
ALTER TABLE supervisor_goals ADD COLUMN evidence_revision INTEGER;
