-- Keep the completion judge's per-goal failure streak when the hub restarts (completion.rs):
-- how many gradings failed in a row, when the next one is due, when the streak began and when
-- the owner was told about it. Unrelated to the report-only wake judge's wake_judge_* (0060).
-- Existing goals start without a streak. The state-event trigger of 0023 fires only on
-- run_state and revision, so writing these columns wakes nothing.
ALTER TABLE supervisor_goals
    ADD COLUMN verify_judge_failures INTEGER NOT NULL DEFAULT 0
        CHECK(verify_judge_failures >= 0);
ALTER TABLE supervisor_goals ADD COLUMN verify_judge_retry_at_ms INTEGER;
ALTER TABLE supervisor_goals ADD COLUMN verify_judge_first_failed_at_ms INTEGER;
ALTER TABLE supervisor_goals ADD COLUMN verify_judge_alerted_at_ms INTEGER;
