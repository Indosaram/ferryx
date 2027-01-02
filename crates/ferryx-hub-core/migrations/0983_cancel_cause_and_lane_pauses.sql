-- Who cancelled a goal was told apart by the words in state_detail; it is a column now.
ALTER TABLE supervisor_goals ADD COLUMN cancel_cause TEXT
    CHECK (cancel_cause IN ('owner','cron_recovered','goal_replaced'));

UPDATE supervisor_goals SET cancel_cause = CASE
        WHEN substr(state_detail, 1, length('CRON_RECOVERED')) = 'CRON_RECOVERED' THEN 'cron_recovered'
        WHEN state_detail = 'BACKLOG_FAILED_GOAL_REPLACED' THEN 'goal_replaced'
        ELSE 'owner' END
 WHERE phase = 'cancelled';

-- The owner is not told of the hub's own cancels, so a notice one left unsent is settled.
UPDATE work_outbox SET accepted_at_ms = CAST(unixepoch('subsec') * 1000 AS INTEGER),
       payload = json_set(payload, '$.accepted', 'settled')
 WHERE kind = 'cancelled' AND accepted_at_ms IS NULL AND goal_id IN
       (SELECT goal_id FROM supervisor_goals WHERE cancel_cause <> 'owner');

-- Nothing has read or written lane pauses since 0980.
DROP TABLE lane_pauses;
