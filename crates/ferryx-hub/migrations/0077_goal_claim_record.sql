-- A supervisor goal no longer closes on its grading: the worker's converged run is a done claim
-- that goes through the lane settlement (claim, objection window, live re-check). The grading
-- the claim rests on (goal and contract revision, execution generation, run provenance and the
-- verdicts' evidence refs) is kept on the lane until the window closes, so the close completes
-- exactly what was claimed, or refuses it when the goal moved meanwhile.
ALTER TABLE lanes ADD COLUMN goal_claim_json TEXT;
