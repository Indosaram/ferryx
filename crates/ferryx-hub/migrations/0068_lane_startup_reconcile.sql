-- When startup reconciliation last looked at this lane. Nullable: lanes written by paths that
-- never reconcile (imports, tests) keep their row unchanged.
ALTER TABLE lanes ADD COLUMN last_reconciled_at TEXT;
