-- Hysteresis for outage alerts (outages.rs). A failure is alerted only after it was observed
-- twice in a row (`fail_streak`), a recovery only after two clean observations in a row
-- (`ok_streak`). `alerted_at` is when the episode's one failure alert was decided; a relapse
-- within an hour of the last reported change is a flap (`flap_count`): the original alert is
-- edited instead of a new one being posted. Rows from before this migration keep their state:
-- `reported_at` is set on every one of them, so none is mistaken for an unreported failure.
ALTER TABLE outages ADD COLUMN fail_streak INTEGER NOT NULL DEFAULT 0;
ALTER TABLE outages ADD COLUMN ok_streak INTEGER NOT NULL DEFAULT 0;
ALTER TABLE outages ADD COLUMN flap_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE outages ADD COLUMN alerted_at TEXT;
-- When the subject's current failure streak and the row's clean streak began: either is
-- confirmed 10 minutes later without a second observation.
ALTER TABLE outages ADD COLUMN failing_since TEXT;
ALTER TABLE outages ADD COLUMN ok_since TEXT;
