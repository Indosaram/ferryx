-- Quiet action-loop items reach a result: a quiet event carries the time its batch is due, and an
-- item records when the lead got it, when it was closed and how.
ALTER TABLE lane_events ADD COLUMN batch_due_at_ms INTEGER;
ALTER TABLE action_loop_outcomes ADD COLUMN delivered_at_ms INTEGER;
ALTER TABLE action_loop_outcomes ADD COLUMN resolved_at_ms INTEGER;
ALTER TABLE action_loop_outcomes ADD COLUMN result TEXT;

-- Quiet events still waiting are due 30 minutes after they were written.
UPDATE lane_events
   SET batch_due_at_ms =
       CAST((julianday(created_at) - 2440587.5) * 86400000 AS INTEGER) + 1800000
 WHERE kind = 'action_loop' AND wake_policy = 'quiet' AND delivered_at IS NULL
   AND EXISTS (SELECT 1 FROM action_loop_outcomes o
                WHERE o.lane_event_id = lane_events.id AND o.status = 'enqueued');
