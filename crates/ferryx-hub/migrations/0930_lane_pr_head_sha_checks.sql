-- Additive PR HEAD SHA and CI checks projection for merge-gate verification.
-- Existing rows default to NULL and remain fully compatible with older readers.
ALTER TABLE lane_pull_requests ADD COLUMN head_sha TEXT;
ALTER TABLE lane_pull_requests ADD COLUMN checks_state TEXT
    CHECK(checks_state IS NULL OR checks_state IN ('passing', 'pending', 'failing'));
