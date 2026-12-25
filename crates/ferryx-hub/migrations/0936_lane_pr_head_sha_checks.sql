-- The PR head commit and rolled-up CI state last read from GitHub. Informational: no settle rule
-- reads them. NULL is a row recorded before these columns, or a PR without checks.
ALTER TABLE lane_pull_requests ADD COLUMN head_sha TEXT;
ALTER TABLE lane_pull_requests ADD COLUMN checks_state TEXT
    CHECK(checks_state IS NULL OR checks_state IN ('passing', 'pending', 'failing'));
