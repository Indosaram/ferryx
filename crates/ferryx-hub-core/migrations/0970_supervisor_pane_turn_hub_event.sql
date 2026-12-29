-- A turn that answered hub events or quoted words (R2A-3): it ran with no owner authority, so a
-- process it left behind must not outlive it into the next owner turn of the same pane.
ALTER TABLE supervisor_pane_turns ADD COLUMN hub_event INTEGER NOT NULL DEFAULT 0;
