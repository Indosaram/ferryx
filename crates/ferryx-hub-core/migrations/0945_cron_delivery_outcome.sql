-- An explicit cron delivery in flight: until this time its outcome is still being decided.
ALTER TABLE cron_runs ADD COLUMN delivery_deadline TEXT;
-- Why a kept explicit delivery did not certainly reach every target.
ALTER TABLE cron_runs ADD COLUMN delivery_error TEXT;
