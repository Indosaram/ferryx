-- The pane process a turn ran in. A turn of more rights than the one before it in the owner's
-- session gets a fresh process only while the pane that ran the earlier turn still runs, so a
-- restart, once done, is never demanded again for the same turns. A turn stored before this
-- column existed is taken to have run in its session's current pane: that is the safe reading,
-- and the next restart replaces the pane.
ALTER TABLE supervisor_pane_turns ADD COLUMN pane TEXT;
UPDATE supervisor_pane_turns
   SET pane = (SELECT s.pane FROM supervisor_pane_sessions s
                WHERE s.session = supervisor_pane_turns.session);
