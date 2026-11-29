-- lanes.status is the lifecycle authority. A supervisor goal may keep scheduling sub-states,
-- but `completed` and `cancelled` are derived terminal states: a goal may never be terminal
-- while its lane is open, so the two machines can no longer disagree. Every terminal goal
-- transition settles its lane first, in the same transaction
-- (crates/ferryx-hub/src/supervisor.rs, `settle_lane_for_goal`), and the triggers below refuse
-- any write that would break the invariant from outside that path.
--
-- Repair old rows in favour of the lane, then refuse any write that would disagree again.
--
-- Which lane status each terminal goal state needs:
--   completed  (the goal path's verified outcome) -> verified_done or closed
--   cancelled  (an owner stop)                    -> failed or closed
-- `closed` is terminal for both: a lane closed on purpose outranks the goal's wording.
--
-- A lane-level repair moves an open lane to the terminal status its terminal goal implies, and
-- records the move in lane_history, so the repair is auditable like every other lane move.
INSERT INTO lane_history(lane_key, at, from_status, to_status, reason)
SELECT key, strftime('%Y-%m-%dT%H:%M:%fZ','now'), status, 'verified_done', 'goal_completed'
  FROM lanes
 WHERE status IN ('queued','working','blocked','done_claimed','not_done')
   AND key IN (SELECT lane_key FROM supervisor_goals WHERE run_state = 'completed');

UPDATE lanes
   SET status = 'verified_done', updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
 WHERE status IN ('queued','working','blocked','done_claimed','not_done')
   AND key IN (SELECT lane_key FROM supervisor_goals WHERE run_state = 'completed');

INSERT INTO lane_history(lane_key, at, from_status, to_status, reason)
SELECT key, strftime('%Y-%m-%dT%H:%M:%fZ','now'), status, 'failed', 'goal_cancelled'
  FROM lanes
 WHERE status IN ('queued','working','blocked','done_claimed','not_done')
   AND key IN (SELECT lane_key FROM supervisor_goals WHERE run_state = 'cancelled');

UPDATE lanes
   SET status = 'failed', updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
 WHERE status IN ('queued','working','blocked','done_claimed','not_done')
   AND key IN (SELECT lane_key FROM supervisor_goals WHERE run_state = 'cancelled');

-- A lane whose status the sentence above does not accept: `cancelled` on a verified_done lane
-- was a goal path that finished, and `completed` on a failed lane was work that did not. The
-- lane's own verdict wins, as it does for every live transition.
--
-- One direction is deliberately left alone: an open goal (`running`, `awaiting_owner`, ...) on a
-- lane that already ended is not rewritten. A failed or closed lane may still have work the owner
-- resumes, and only the owner may decide that; the goal simply may not become terminal without a
-- terminal lane.
UPDATE supervisor_goals
   SET run_state = 'completed', updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
 WHERE run_state = 'cancelled'
   AND lane_key IN (SELECT key FROM lanes WHERE status = 'verified_done');

UPDATE supervisor_goals
   SET run_state = 'cancelled', updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
 WHERE run_state = 'completed'
   AND lane_key IN (SELECT key FROM lanes WHERE status = 'failed');

-- SQLite initializes sqlite_sequence with seq=0 when an INSERT/trigger statement compiles even
-- if zero rows matched; remove empty 0-seq entries so upgrading an empty supervisor DB leaves
-- sqlite_sequence untouched.
DELETE FROM sqlite_sequence
 WHERE seq = 0
   AND name IN ('lane_history', 'supervisor_state_events');

CREATE TRIGGER IF NOT EXISTS trg_supervisor_goal_lifecycle_insert
BEFORE INSERT ON supervisor_goals
FOR EACH ROW
WHEN NEW.run_state IN ('completed','cancelled')
 AND NOT EXISTS(
      SELECT 1 FROM lanes
       WHERE key = NEW.lane_key
         AND (
           status = 'closed'
           OR (NEW.run_state = 'completed' AND status = 'verified_done')
           OR (NEW.run_state = 'cancelled' AND status = 'failed')
         ))
BEGIN
  SELECT RAISE(ABORT, 'lane_goal_state_mismatch');
END;

CREATE TRIGGER IF NOT EXISTS trg_supervisor_goal_lifecycle_update
BEFORE UPDATE ON supervisor_goals
FOR EACH ROW
WHEN NEW.run_state IN ('completed','cancelled')
 AND NOT EXISTS(
      SELECT 1 FROM lanes
       WHERE key = NEW.lane_key
         AND (
           status = 'closed'
           OR (NEW.run_state = 'completed' AND status = 'verified_done')
           OR (NEW.run_state = 'cancelled' AND status = 'failed')
         ))
BEGIN
  SELECT RAISE(ABORT, 'lane_goal_state_mismatch');
END;
