-- Why a lane is still queued (e.g. BUILD_LANES_FULL), shown by status and chat views.
ALTER TABLE lanes ADD COLUMN queued_reason TEXT;
