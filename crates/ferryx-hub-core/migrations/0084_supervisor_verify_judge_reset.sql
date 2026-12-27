-- A completion judge failure streak (0083) belongs to one goal revision in `verifying`. An owner
-- correction (a new revision) or the goal leaving `verifying` ends it, so a later run neither
-- waits out the old retry time, starts from the old failure count, nor is kept silent by the
-- old alert time (completion.rs). A trigger covers every path that moves a goal, in the same
-- statement. Writing only the streak columns does not fire it (they are not in UPDATE OF), and
-- the 0023 state-event trigger does not fire on this trigger's write either.
CREATE TRIGGER IF NOT EXISTS trg_supervisor_goal_verify_judge_reset
AFTER UPDATE OF run_state, revision ON supervisor_goals
FOR EACH ROW
WHEN (NEW.revision <> OLD.revision
      OR (OLD.run_state = 'verifying' AND NEW.run_state <> 'verifying'))
 AND (NEW.verify_judge_failures <> 0
      OR NEW.verify_judge_retry_at_ms IS NOT NULL
      OR NEW.verify_judge_first_failed_at_ms IS NOT NULL
      OR NEW.verify_judge_alerted_at_ms IS NOT NULL)
BEGIN
  UPDATE supervisor_goals
     SET verify_judge_failures = 0,
         verify_judge_retry_at_ms = NULL,
         verify_judge_first_failed_at_ms = NULL,
         verify_judge_alerted_at_ms = NULL
   WHERE goal_id = NEW.goal_id;
END;
